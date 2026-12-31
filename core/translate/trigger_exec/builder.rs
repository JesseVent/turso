//! The builder that writes the body of a trigger.
//!
//! Core runs each trigger that fires as a subprogram of the statement that
//! fires it. The subprogram reads the columns of the NEW and OLD rows that it
//! needs as parameters, and it can write a column of NEW back into the
//! statement. [TriggerBodyBuilder] writes the body of this subprogram. Its
//! public operations write the commands of the trigger into the body. Core
//! starts and ends the body, and keeps everything around it: the selection of
//! the triggers that fire, their order, the WHEN condition and the call.
//!
//! A function whose body is a list of statements has such a body too. Its
//! subprogram reads the arguments of the call as parameters, and writes the
//! value that it returns into one more parameter.
//!
//! Each operation of [TriggerBodyBuilder] adds code to the body. Its name and
//! its comment say what the code does, not which statement of a trigger
//! language uses it. An operation comes only with the change that needs it.
//!
//! The code that runs can end before the end of the body: a return, a skip
//! of the row or an error ends it. The builder remembers whether the code at
//! the place of the next operation can run, and an operation at a place that
//! no code reaches fails an assertion.

use std::num::NonZero;

use compact_str::CompactString;

use crate::alloc::{DynBox, StatementAllocationSite};
use crate::ast::{self, Expr, TriggerTime};
use crate::dialect::{AssignKind, AssignTarget, FunctionSettings};
use crate::error::SQLITE_ERROR;
use crate::namespace::NamespaceRef;
use crate::schema::{BTreeTable, Column, Trigger};
use crate::sync::Arc;
use crate::translate::collate::column_collation;
use crate::translate::emitter::new_values::emit_converted_value;
use crate::translate::emitter::Resolver;
use crate::translate::expr::{emit_output_text, BindScope};
use crate::translate::plan::{result_value_types, ColumnMask, Plan, QueryDestination};
use crate::translate::select::{bind_query, compile_query, translate_select};
use crate::translate::subprogram::{build_subprogram, BuiltSubprogram};
use crate::translate::{new_program_builder, translate_inner, ProgramBuilder, ProgramBuilderOpts};
use crate::util::{visit_expr_with_subqueries_mut, visit_stmt_mut};
use crate::vdbe::builder::CursorType;
use crate::vdbe::insn::{to_u32, DialectHalt, HaltAction, HaltRegisters, Insn};
use crate::vdbe::{BranchOffset, CursorID};
use crate::{bail_parse_error, Connection, QueryMode, Result};

use super::{
    assigned_column, check_function_calls, resolve_row_reference, BodyKey, BodySettings, CodeStart,
    FunctionCall, TriggerRow,
};

/// Writes the body of one trigger into a subprogram. The dialect of the
/// trigger writes its commands with it (see
/// [crate::Dialect::compile_trigger_body]). Each `append_` call adds code
/// after the code that is already there, so the order of the calls is the
/// order in which the body runs.
pub struct TriggerBodyBuilder<'a> {
    /// The program of the body.
    program: DynBox<ProgramBuilder>,
    /// Compiles the statements of the body: a fork of the resolver of the
    /// statement that fires the trigger, which finds the tables of the body
    /// in the database of the trigger.
    resolver: Resolver<'a>,
    connection: &'a Arc<Connection>,
    owner: BodyOwner<'a>,
    inputs: BodyInputs,
    /// The columns of NEW that the body assigns.
    assigned_new_columns: ColumnMask,
    conflict_override: Option<ast::ResolveType>,
    database: Option<ast::Name>,
    /// Whether code of the body can raise an error that undoes the firing
    /// statement (ABORT). The analysis of an INSERT, UPDATE or DELETE sets the
    /// flag of the program in place of adding to it, so each operation sets
    /// the flag of the program before its code, and adds the flag after its
    /// code to this one.
    may_abort: bool,
    /// The cursors from here on can still be open: the next statement closes
    /// them.
    first_open_cursor: CursorID,
    /// Whether the code at the place of the next operation does not run,
    /// because a return, a skip of the row or an error ended the code before
    /// it.
    ended: bool,
    /// Whether the firing statement can go on with its row after the body.
    keeps_row: bool,
    /// The variables of the body, in the order of their declaration. A
    /// [BodyVariable] is a place in this list.
    variables: Vec<Variable>,
}

impl<'a> TriggerBodyBuilder<'a> {
    /// Starts the body of `key`, the trigger on `table` that a statement
    /// fires, with the `settings` of the program of the statement. `depth`
    /// is the nesting level of the body.
    ///
    /// This function is not inlined, so that the forked [Resolver] and the
    /// other values that it makes are not in the frame of its caller while the
    /// body compiles. The compilation of nested triggers recurses through that
    /// frame (see [translate_inner]).
    #[inline(never)]
    pub(super) fn new(
        resolver: &Resolver<'a>,
        settings: &'a BodySettings,
        key: &'a BodyKey,
        table: &'a Arc<BTreeTable>,
        depth: usize,
    ) -> Result<Box<Self>> {
        let trigger = &key.trigger;
        let namespace = key.namespace;
        // A statement of a trigger in an attached database writes an
        // unqualified table of that database. A trigger in the main or the
        // temp database keeps the name unqualified, so that the name finds a
        // table by the rules of SQLite: first in temp, then in main.
        //
        // FIXME(pg-search-path): this qualifier finds the target of a
        // statement of the body by the rules of SQLite, for each dialect.
        // PostgreSQL finds it by the search path: a trigger on s.t whose
        // function writes `log` writes public.log with the default search
        // path. The resolver of the body below already finds the tables that
        // the body reads by the search path when the dialect does
        // (NameFacts::trigger_body_looks_up_tables_as_statement), and this
        // qualifier will follow it. Also, `namespace` is the database of the
        // table and not of the trigger, so a TEMP trigger on a table of an
        // attached database qualifies its targets with that database, where
        // SQLite finds them in temp, then main, then the attached databases.
        let database = if namespace == NamespaceRef::root_of(crate::MAIN_DB_ID)
            || namespace == NamespaceRef::root_of(crate::TEMP_DB_ID)
        {
            None
        } else {
            resolver.name_of_namespace(namespace).map(ast::Name::exact)
        };
        // The body finds its tables in the database of the trigger. A temp
        // trigger is in the temp database, whatever the database of its table.
        let trigger_namespace = if trigger.temporary {
            NamespaceRef::root_of(crate::TEMP_DB_ID)
        } else {
            namespace
        };
        // new_program_builder makes the large builder in its own stack frame,
        // and not in the frame of this function.
        let mut body_program = new_program_builder(
            &settings.connection,
            StatementAllocationSite::TriggerProgramBuilder,
            || {
                ProgramBuilder::new_for_trigger(
                    QueryMode::Normal,
                    settings.ident_rules,
                    settings.capture_data_changes_info.clone(),
                    ProgramBuilderOpts::new(1, 32, 2),
                    trigger.clone(),
                    settings.mvcc_enabled,
                    depth,
                )
            },
        )?;
        // The triggers that the body fires take the same conflict resolution.
        if let Some(conflict_override) = key.conflict_override {
            body_program.set_trigger_conflict_override(conflict_override);
        }
        body_program.prologue();
        Ok(Box::new(Self {
            program: body_program,
            resolver: resolver.fork_for_trigger_body(trigger_namespace, trigger.name.clone()),
            connection: &settings.connection,
            owner: BodyOwner::Trigger { trigger, table },
            inputs: BodyInputs::new(
                table,
                TriggerRow::New.exists_for(&trigger.event),
                TriggerRow::Old.exists_for(&trigger.event),
            ),
            assigned_new_columns: ColumnMask::default(),
            conflict_override: key.conflict_override,
            database,
            may_abort: false,
            first_open_cursor: 0,
            ended: false,
            keeps_row: false,
            variables: Vec::new(),
        }))
    }

    /// Starts the body of the function `call`, which a statement calls, with
    /// the `settings` of the program of the statement. `result` is the type
    /// that the function returns, and `depth` the nesting level of the body.
    ///
    /// The body reads argument n as parameter n, and gives its value back in
    /// the parameter after the last argument. The first variables of the body
    /// are the parameters of the function (see [Self::parameter]).
    #[inline(never)]
    pub(super) fn new_for_function(
        resolver: &Resolver<'a>,
        settings: &'a BodySettings,
        call: &FunctionCall,
        result: ast::DialectType,
        function_settings: &FunctionSettings,
        depth: usize,
    ) -> Result<Box<Self>> {
        let mut program = new_program_builder(
            &settings.connection,
            StatementAllocationSite::TriggerProgramBuilder,
            || {
                ProgramBuilder::new_for_subprogram(
                    QueryMode::Normal,
                    settings.ident_rules,
                    settings.capture_data_changes_info.clone(),
                    ProgramBuilderOpts::new(1, 32, 2),
                    settings.mvcc_enabled,
                    depth,
                )
            },
        )?;
        program.prologue();
        let body_resolver = resolver.fork_for_function(function_settings, &settings.connection);
        program.function_settings = Some(Box::new(function_settings.clone()));
        let parameter =
            |position: usize| NonZero::new(position + 1).expect("a parameter number starts at 1");
        let mut builder = Box::new(Self {
            program,
            resolver: body_resolver,
            connection: &settings.connection,
            owner: BodyOwner::Function {
                result: ast::ValueType {
                    ty: result,
                    collation: ast::CollationId::NONE,
                },
                output: parameter(call.arguments.len()),
            },
            inputs: BodyInputs {
                new: None,
                old: None,
                reads: Vec::new(),
            },
            assigned_new_columns: ColumnMask::default(),
            conflict_override: None,
            database: None,
            may_abort: false,
            first_open_cursor: 0,
            ended: false,
            keeps_row: false,
            variables: Vec::new(),
        });
        for (position, argument) in call.arguments.iter().enumerate() {
            // A parameter that has a collation has the collation of the call.
            let ty = ast::ValueType {
                ty: ast::DialectType::plain(argument.ty.id),
                collation: if argument.collation == ast::CollationId::NONE {
                    ast::CollationId::NONE
                } else {
                    call.input_collation
                },
            };
            let BodyVariable(variable) = builder.declare_variable("", ty);
            let dest = builder.variables[variable].register;
            builder.program.emit_insn(Insn::Param {
                index: parameter(position),
                dest,
            });
        }
        Ok(builder)
    }

    /// The variable that holds the parameter at `position`, from 0, of the
    /// function of the body. It holds the argument when the body starts.
    pub fn parameter(&self, position: usize) -> BodyVariable {
        assert!(
            matches!(&self.owner, BodyOwner::Function { output, .. } if position + 1 < output.get()),
            "only the body of a function has parameters"
        );
        BodyVariable(position)
    }

    /// Appends the end of the body of a function that gives `value` to the
    /// statement that calls the function. The value is converted to the
    /// return type as [AssignKind::Variable] says. Fails if the value has a
    /// set-returning call.
    #[turso_macros::funnel(id = "new-row-write")]
    pub fn append_return_value(&mut self, value: ast::Expr) -> Result<()> {
        self.assert_reachable();
        let BodyOwner::Function { result, output } = self.owner else {
            unreachable!("the body of a trigger returns no value")
        };
        self.program.set_may_abort(false);
        let resolver = &self.resolver;
        let target = AssignTarget {
            column: "return value",
            ty: result,
            kind: AssignKind::Variable,
        };
        let src = emit_typed_value(
            &mut self.program,
            resolver,
            self.connection,
            scalar_select(value, ast::Name::exact_str("value")),
            "a value that a function returns",
            |plan| resolver.typing.assign_query_value(plan, &target),
        )?;
        self.program
            .emit_insn(Insn::SetParam { index: output, src });
        self.may_abort |= self.program.may_abort();
        self.append_return();
        Ok(())
    }

    /// Appends `statement`, compiled as core compiles it at the top level.
    /// `NEW.c` and `OLD.c` in any part of it read the columns of the rows of
    /// the trigger. Rows that it returns are discarded. After a statement that
    /// changes rows, the body resets the count of changed rows, so that the
    /// firing statement does not count them. Fails for a statement other than
    /// INSERT, UPDATE, DELETE and SELECT.
    pub fn append_statement(&mut self, mut statement: Box<ast::Stmt>) -> Result<()> {
        self.assert_reachable();
        let changes_rows = self.prepare_statement(&mut statement)?;
        self.close_cursors();
        // The translation of an INSERT, UPDATE or DELETE sets the flag from
        // its own analysis, or keeps this conservative value. A SELECT does
        // not set it: it may abort only through the function calls and
        // RAISE(ABORT) expressions that the program builder records itself.
        let is_select = matches!(*statement, ast::Stmt::Select(_));
        self.program.set_may_abort(!is_select);
        let checks = PermissionChecks::start(&mut self.program, &self.resolver);
        translate_inner(
            statement,
            &mut self.resolver,
            &mut self.program,
            self.connection,
            "trigger subprogram",
            &BindScope::default(),
        )?;
        checks.end(&mut self.program, &self.resolver);
        self.may_abort |= self.program.may_abort();
        if changes_rows {
            self.program.emit_insn(Insn::ResetCount);
        }
        Ok(())
    }

    /// Makes the statements and the expressions that come next read the
    /// variables in `names`: each has the parts of a name, such as `x` or
    /// `b.x`, and the expression that reads the variable. A later variable
    /// hides an earlier one with the same name. A name that is also a column
    /// of the statement is an error.
    pub fn set_names(&mut self, names: &[(Vec<String>, ast::Expr)]) {
        self.resolver.body_names = std::cell::RefCell::new(Some(names.into()));
    }

    /// Appends `statement` as [Self::append_statement] does, and keeps its
    /// first row. The statement stops after the number of rows of `stop`, if
    /// any. Only a SELECT can stop, because an INSERT, UPDATE or DELETE must
    /// change each row.
    ///
    /// The code after this one can read the row. See [QueryRow].
    pub fn append_query(
        &mut self,
        mut statement: Box<ast::Stmt>,
        stop: Option<StopAfter>,
    ) -> Result<QueryRow> {
        self.assert_reachable();
        let changes_rows = self.prepare_statement(&mut statement)?;
        assert!(
            stop.is_none() || !changes_rows,
            "a statement that changes rows runs to its end"
        );
        self.close_cursors();
        let first = self.program.alloc_registers(2);
        let second = first + 1;
        self.program.emit_null(first, Some(second));
        // The number of the columns is known after the translation, so the code
        // that sets them to NULL comes before the statement by a jump.
        let clear = self.program.allocate_label();
        let run = self.program.allocate_label();
        self.program.emit_insn(Insn::Goto { target_pc: clear });
        self.program.preassign_label_to_next_insn(run);
        self.program.set_may_abort(changes_rows);
        self.program.result_columns.clear();
        let start = self.program.insns.len();
        let checks = PermissionChecks::start(&mut self.program, &self.resolver);
        translate_inner(
            statement,
            &mut self.resolver,
            &mut self.program,
            self.connection,
            "trigger subprogram",
            &BindScope::default(),
        )?;
        checks.end(&mut self.program, &self.resolver);
        self.may_abort |= self.program.may_abort();
        let types = result_value_types(&self.program.result_columns);
        let count = self.program.result_columns.len();
        self.program.result_columns.clear();
        self.program.result_column_types = None;
        let end = self.program.allocate_label();
        if changes_rows {
            // A statement without RETURNING gives no row, but it can change some.
            let changed = self.program.alloc_register();
            self.program.emit_insn(Insn::ChangeCount { dest: changed });
            self.program.emit_insn(Insn::ResetCount);
            self.program.emit_insn(Insn::IfNot {
                reg: changed,
                target_pc: end,
                jump_if_null: true,
            });
            self.program.emit_int(1, first);
        }
        self.program.emit_insn(Insn::Goto { target_pc: end });

        // Each row that the statement gives runs the code that keeps it, in
        // place of the instruction that sends the row to a client.
        let row = self.program.alloc_registers(count.max(1));
        let mut handlers: Vec<(usize, BranchOffset)> = Vec::new();
        let return_reg = self.program.alloc_register();
        for index in start..self.program.insns.len() {
            let Insn::ResultRow { start_reg, .. } = self.program.insns[index] else {
                continue;
            };
            let known = handlers.iter().find(|(from, _)| *from == start_reg);
            let target_pc = match known {
                Some((_, handler)) => *handler,
                None => {
                    let handler = self.program.allocate_label();
                    handlers.push((start_reg, handler));
                    handler
                }
            };
            self.program.insns[index] = Insn::Gosub {
                target_pc,
                return_reg,
            };
        }
        for (from, handler) in handlers {
            self.program.preassign_label_to_next_insn(handler);
            let is_second = self.program.allocate_label();
            self.program.emit_insn(Insn::NotNull {
                reg: first,
                target_pc: is_second,
            });
            self.program.emit_insn(Insn::Copy {
                src_reg: from,
                dst_reg: row,
                extra_amount: count - 1,
            });
            self.program.emit_int(1, first);
            self.emit_end_of_row(stop == Some(StopAfter::OneRow), return_reg, end);
            self.program.preassign_label_to_next_insn(is_second);
            self.program.emit_int(1, second);
            self.emit_end_of_row(stop == Some(StopAfter::TwoRows), return_reg, end);
        }
        self.program.preassign_label_to_next_insn(clear);
        self.program.emit_null(row, Some(row + count.max(1) - 1));
        self.program.emit_insn(Insn::Goto { target_pc: run });
        self.program.preassign_label_to_next_insn(end);
        let read = |register: usize, ty: ast::ValueType| {
            ast::Expr::Typed(Box::new(ast::Typed::ExecParam {
                register,
                ty: ty.ty,
                collation: ty.collation,
            }))
        };
        Ok(QueryRow {
            values: types
                .unwrap_or_default()
                .into_iter()
                .enumerate()
                .map(|(position, ty)| read(row + position, ty))
                .collect(),
            first,
            second,
        })
    }

    /// Emits the end of the code that keeps a row: the statement goes on with
    /// its next row, or stops if `stops`.
    fn emit_end_of_row(&mut self, stops: bool, return_reg: usize, end: BranchOffset) {
        self.program.emit_insn(if stops {
            Insn::Goto { target_pc: end }
        } else {
            Insn::Return {
                return_reg,
                can_fallthrough: false,
            }
        });
    }

    /// Appends code that runs `then` when `row` has the rows that `test`
    /// says, and else `otherwise`.
    pub fn append_if_rows<T, O>(
        &mut self,
        row: &QueryRow,
        test: RowTest,
        then: T,
        otherwise: O,
    ) -> Result<()>
    where
        T: FnOnce(&mut Self) -> Result<()>,
        O: FnOnce(&mut Self) -> Result<()>,
    {
        self.assert_reachable();
        let (other, end) = (self.program.allocate_label(), self.program.allocate_label());
        let reg = match test {
            RowTest::HasRow => row.first,
            RowTest::HasSecondRow => row.second,
        };
        self.program.emit_insn(Insn::IsNull {
            reg,
            target_pc: other,
        });
        let then_ends = self.append_branch(then)?;
        if !then_ends {
            self.program.emit_insn(Insn::Goto { target_pc: end });
        }
        self.program.preassign_label_to_next_insn(other);
        let otherwise_ends = self.append_branch(otherwise)?;
        self.program.preassign_label_to_next_insn(end);
        self.ended = then_ends && otherwise_ends;
        Ok(())
    }

    /// Appends the end of the body that skips the row of the firing statement,
    /// as `RAISE(IGNORE)` does: the firing statement does not write, delete or
    /// count the row, and the later triggers of the row do not run.
    pub fn append_skip_row(&mut self) {
        self.assert_reachable();
        self.program.emit_raise_ignore();
        self.ended = true;
    }

    /// Appends the end of the body after which the firing statement goes on
    /// with its row, as after the last operation of the body: the statement
    /// writes or deletes the row, with the values that the body assigned to
    /// NEW.
    pub fn append_return(&mut self) {
        self.assert_reachable();
        self.keeps_row = true;
        // The halt of the end of a trigger program (see ProgramBuilder::epilogue).
        self.program.emit_insn(Insn::Halt {
            constraint_info: None,
            err_code: 0,
            description: CompactString::const_new("trigger"),
            on_error: HaltAction::ABORT,
            description_reg: None,
        });
        self.ended = true;
    }

    /// Appends code that runs one of several branches. Each branch is a
    /// condition and the function that writes the operations of the branch
    /// with this builder. The body computes the conditions in their order
    /// until one is true, and runs the branch of that condition. A condition
    /// that is false or NULL is not true. When no condition is true, the body
    /// runs the operations that `otherwise` writes. A condition is converted
    /// to the boolean type as [AssignKind::Condition] says, and `NEW.c` and
    /// `OLD.c` in it read the columns of the rows of the trigger.
    ///
    /// The code after the branches runs unless each branch ends, `otherwise`
    /// included. The cursors that a condition opens are closed after the
    /// condition, on both paths, and a branch closes the cursors that it
    /// opened.
    pub fn append_if<B, O>(
        &mut self,
        branches: impl IntoIterator<Item = (ast::Expr, B)>,
        otherwise: O,
    ) -> Result<()>
    where
        B: FnOnce(&mut Self) -> Result<()>,
        O: FnOnce(&mut Self) -> Result<()>,
    {
        self.assert_reachable();
        let end = self.program.allocate_label();
        let mut each_branch_ends = true;
        for (condition, branch) in branches {
            let next = self.program.allocate_label();
            let reg = self.emit_condition(condition)?;
            // A condition such as `EXISTS (SELECT 1 FROM t)` opens a cursor,
            // which the code after it does not use.
            self.close_cursors();
            self.program.emit_insn(Insn::IfNot {
                reg,
                target_pc: next,
                jump_if_null: true,
            });
            if !self.append_branch(branch)? {
                each_branch_ends = false;
                self.program.emit_insn(Insn::Goto { target_pc: end });
            }
            self.program.preassign_label_to_next_insn(next);
        }
        each_branch_ends &= self.append_branch(otherwise)?;
        self.program.preassign_label_to_next_insn(end);
        self.ended = each_branch_ends;
        Ok(())
    }

    /// Computes `condition`, the condition of a branch of [Self::append_if],
    /// into a new register.
    fn emit_condition(&mut self, mut condition: ast::Expr) -> Result<usize> {
        visit_expr_with_subqueries_mut(&mut condition, &mut self.row_references())?;
        // As for a SELECT, the program builder records the function calls
        // and RAISE(ABORT) expressions that may abort.
        self.program.set_may_abort(false);
        let resolver = &self.resolver;
        let reg = emit_typed_value(
            &mut self.program,
            resolver,
            self.connection,
            scalar_select(condition, ast::Name::exact_str("condition")),
            "a condition of a trigger",
            |plan| {
                resolver
                    .typing
                    .assign_query_condition(plan, &resolver.catalog)
            },
        )?;
        self.may_abort |= self.program.may_abort();
        Ok(reg)
    }

    /// Appends the operations that `branch`, a branch of [Self::append_if],
    /// writes. Returns whether the code of the branch ends. A branch whose
    /// code does not end closes its cursors, so that the code after the
    /// branches does not keep them open.
    fn append_branch(&mut self, branch: impl FnOnce(&mut Self) -> Result<()>) -> Result<bool> {
        branch(self)?;
        let ended = std::mem::take(&mut self.ended);
        if !ended {
            self.close_cursors();
        }
        Ok(ended)
    }

    /// Appends the end of the body that raises `error`: the body stops, and
    /// the firing statement fails with the error, which undoes the changes of
    /// the statement. The body computes the texts of the error here, in their
    /// order.
    pub fn append_error(&mut self, error: BodyError) -> Result<()> {
        self.assert_reachable();
        let BodyError { code, texts } = error;
        // A text that the error does not have stays NULL.
        let message = self.program.alloc_registers(3);
        let (detail, hint) = (message + 1, message + 2);
        self.program.emit_null(message, Some(hint));
        let mut fields = Vec::with_capacity(texts.len());
        for (field, parts) in texts {
            assert!(
                !fields.contains(&field),
                "an error of a trigger body has each text at most one time"
            );
            fields.push(field);
            let dest = match field {
                ErrorField::Message => message,
                ErrorField::Detail => detail,
                ErrorField::Hint => hint,
            };
            self.emit_error_text(parts, dest)?;
        }
        assert!(
            fields.contains(&ErrorField::Message),
            "an error of a trigger body has a message"
        );
        self.emit_dialect_halt(code, message, detail, hint);
        self.may_abort = true;
        self.ended = true;
        Ok(())
    }

    /// Computes the text of `parts` into `dest`: the texts of the parts, one
    /// after the other.
    fn emit_error_text(&mut self, parts: Vec<TextPart>, dest: usize) -> Result<()> {
        let count = parts.len();
        let start = self.program.alloc_registers(count.max(1));
        for (reg, part) in (start..).zip(parts) {
            match part {
                TextPart::Fixed(text) => self.program.emit_string8(text, reg),
                TextPart::Value(value, if_null) => {
                    self.emit_value_text(value, reg)?;
                    let not_null = self.program.allocate_label();
                    self.program.emit_insn(Insn::NotNull {
                        reg,
                        target_pc: not_null,
                    });
                    match if_null {
                        IfNull::Text(text) => self.program.emit_string8(text.to_string(), reg),
                        IfNull::Fail { code, message } => {
                            let text = self.program.alloc_register();
                            self.program.emit_string8(message.to_string(), text);
                            let null = self.program.alloc_register();
                            self.program.emit_null(null, None);
                            self.emit_dialect_halt(code, text, null, null);
                        }
                    }
                    self.program.preassign_label_to_next_insn(not_null);
                }
            }
        }
        if count == 0 {
            self.program.emit_string8(String::new(), dest);
            return Ok(());
        }
        self.program.emit_insn(Insn::Copy {
            src_reg: start,
            dst_reg: dest,
            extra_amount: 0,
        });
        for reg in start + 1..start + count {
            self.program.emit_insn(Insn::Concat {
                lhs: dest,
                rhs: reg,
                dest,
            });
        }
        Ok(())
    }

    /// Emits the halt that raises the error of the dialect with the code
    /// `code`, whose message, detail and hint are in the registers `message`,
    /// `detail` and `hint`. The detail and the hint are NULL when the error
    /// does not have them. The halt can abort the statement (see
    /// ProgramBuilder::halt_may_abort).
    fn emit_dialect_halt(
        &mut self,
        code: &'static str,
        message: usize,
        detail: usize,
        hint: usize,
    ) {
        self.program.emit_insn(Insn::Halt {
            constraint_info: None,
            err_code: SQLITE_ERROR,
            description: CompactString::default(),
            on_error: HaltAction::ABORT,
            description_reg: Some(Box::new(HaltRegisters {
                message: to_u32(message),
                dialect: Some(DialectHalt {
                    code,
                    detail: to_u32(detail),
                    hint: to_u32(hint),
                }),
            })),
        });
    }

    /// Computes `value` into `dest` as text: the text that the output function
    /// of its type gives, or NULL. A value without a type of the dialect is
    /// shown as it is stored, as in the error of `RAISE` in SQLite.
    fn emit_value_text(&mut self, mut value: ast::Expr, dest: usize) -> Result<()> {
        visit_expr_with_subqueries_mut(&mut value, &mut self.row_references())?;
        self.program.set_may_abort(false);
        let checks = PermissionChecks::start(&mut self.program, &self.resolver);
        let reg = self.program.alloc_register();
        let resolver = &self.resolver;
        let query = bind_query(
            scalar_select(value, ast::Name::exact_str("text")),
            resolver,
            &mut self.program.binding(),
            scalar_destination(reg),
            self.connection,
            &BindScope::default(),
            false,
        )?;
        refuse_set_returning_call(&query.plan, "a text of an error of a trigger")?;
        let value_type = query.plan.result_value_types();
        compile_query(query, resolver, &mut self.program, self.connection)?;
        checks.end(&mut self.program, resolver);
        let text = match value_type.as_deref() {
            Some([ty]) => emit_output_text(&mut self.program, resolver, ty.ty.id, reg)?,
            Some(types) => unreachable!("a query of one value has {} types", types.len()),
            None => reg,
        };
        self.program.emit_insn(Insn::Copy {
            src_reg: text,
            dst_reg: dest,
            extra_amount: 0,
        });
        self.may_abort |= self.program.may_abort();
        Ok(())
    }

    /// Closes the b-tree cursors that the body opened before. The next
    /// statement does not use them, and each write to a table saves the
    /// position of the other cursors that are open on this table. The cursors
    /// of the last statement need no instruction, because the program closes
    /// all its cursors when it ends.
    #[inline(never)]
    fn close_cursors(&mut self) {
        let end = self.program.cursor_ref.len();
        for cursor_id in self.first_open_cursor..end {
            let (_, cursor_type) = &self.program.cursor_ref[cursor_id];
            if matches!(
                cursor_type,
                CursorType::BTreeTable(_) | CursorType::BTreeIndex(_)
            ) {
                self.program.emit_insn(Insn::Close { cursor_id });
            }
        }
        self.first_open_cursor = end;
    }

    /// Refuses a statement that a trigger body cannot run, and rewrites NEW
    /// and OLD in `statement`. Returns whether the statement changes rows.
    /// This function is not inlined, so that its values are not in the frame
    /// of [Self::append_statement] while the statement compiles.
    #[inline(never)]
    fn prepare_statement(&mut self, statement: &mut ast::Stmt) -> Result<bool> {
        // The grammar of SQLite allows only these statements in a trigger.
        // A statement from other code can be of any kind, and most kinds
        // cannot run inside the statement that fires the trigger: BEGIN
        // starts a transaction, VACUUM fails while a read lock is held, and
        // DROP TRIGGER drops the trigger that runs. A new kind of statement
        // is refused until it is allowed here.
        let changes_rows = match statement {
            ast::Stmt::Insert { .. } | ast::Stmt::Update(_) | ast::Stmt::Delete { .. } => true,
            ast::Stmt::Select(_) => false,
            _ => bail_parse_error!(
                "a trigger body can run only INSERT, UPDATE, DELETE and SELECT statements"
            ),
        };
        visit_stmt_mut(statement, &mut self.row_references())?;
        Ok(changes_rows)
    }

    /// Appends an assignment of `value` to the column `column` of the NEW row:
    /// the row that the firing statement writes. The value is converted to the
    /// type of the column, and a later read of the column, in this body or
    /// after it, reads the new value. Fails if the trigger has no NEW row that
    /// it can change (an AFTER trigger, or a DELETE trigger), if the table has
    /// no column `column`, if the column is the rowid, or if the value has a
    /// set-returning call. An assignment to a generated column has no effect
    /// on the row, because the firing statement computes the column after its
    /// BEFORE triggers.
    ///
    /// This function is not inlined, so that its values are not in the frame
    /// of its caller, through which the compilation of nested triggers
    /// recurses (see [translate_inner]).
    #[inline(never)]
    #[turso_macros::funnel(
        id = "new-row-write",
        bans = ["Insn::SetParam { $$$ }"],
        scope = ["core/translate/**/*.rs"],
    )]
    pub fn append_new_row_assignment(
        &mut self,
        column: &ast::Name,
        mut value: ast::Expr,
    ) -> Result<()> {
        self.assert_reachable();
        let BodyOwner::Trigger { trigger, table } = self.owner else {
            unreachable!("the body of a function has no NEW row")
        };
        let is_before = trigger.time == TriggerTime::Before;
        let has_new = TriggerRow::New.exists_for(&trigger.event);
        if !is_before || !has_new {
            bail_parse_error!(
                "only a BEFORE INSERT or UPDATE trigger can set NEW.{}",
                column.as_str()
            );
        }
        let (index, table_column) = assigned_column(table, column)?;
        if table_column.is_rowid_alias() {
            bail_parse_error!("a trigger cannot set the rowid NEW.{}", column.as_str());
        }
        let parameter = self.inputs.param(TriggerRow::New, Some(index));
        visit_expr_with_subqueries_mut(&mut value, &mut self.row_references())?;
        let select = scalar_select(value, column.clone());
        // The value is computed as a scalar subquery, so it can have
        // subqueries. As for a SELECT, the program builder records the
        // function calls and RAISE(ABORT) expressions that may abort.
        self.program.set_may_abort(false);
        let resolver = &self.resolver;
        let connection = self.connection;
        let value_reg = match table_column.value_type() {
            Some(ty) => {
                let target = AssignTarget {
                    column: table_column.name.as_str(),
                    ty,
                    kind: AssignKind::NewRow,
                };
                emit_typed_value(
                    &mut self.program,
                    resolver,
                    connection,
                    select,
                    "a value that a trigger assigns to NEW",
                    |plan| resolver.typing.assign_query_value(plan, &target),
                )?
            }
            None => {
                emit_converted_value(&mut self.program, resolver, table, index, |program, reg| {
                    translate_select(
                        select,
                        resolver,
                        program,
                        scalar_destination(reg),
                        connection,
                        &BindScope::default(),
                    )
                    .map(|_| ())
                })?
            }
        };
        // A read of NEW is a parameter, and the compiler takes a parameter as
        // a constant. A later read sees the new value only because this
        // program does not give the register of a constant to an equal
        // constant, and does not move its constants to an init section (see
        // ProgramBuilder::emit_constant_insns).
        self.program.emit_insn(Insn::SetParam {
            index: parameter,
            src: value_reg,
        });
        self.assigned_new_columns.set(index)?;
        self.may_abort |= self.program.may_abort();
        Ok(())
    }

    /// Declares a variable of the body, named `name`, whose values have the
    /// type `ty`. The variable holds NULL each time the body starts, until the
    /// body assigns it (see [Self::append_variable_assignment]).
    /// [Self::variable] reads it.
    ///
    /// The body keeps the value in one of its registers, and not in a
    /// parameter, as it keeps NEW and OLD: the body sets a parameter only
    /// with the write of a column of NEW (see
    /// [Self::append_new_row_assignment]), and a parameter needs a register
    /// of the statement that fires the trigger.
    pub fn declare_variable(&mut self, name: &str, ty: ast::ValueType) -> BodyVariable {
        let register = self.program.alloc_register();
        self.variables.push(Variable {
            name: name.to_string(),
            ty,
            register,
        });
        BodyVariable(self.variables.len() - 1)
    }

    /// An expression that reads `variable`: the value of the variable when
    /// the body computes the expression. It has the type of the variable.
    pub fn variable(&self, variable: BodyVariable) -> ast::Expr {
        let Variable { ty, register, .. } = &self.variables[variable.0];
        ast::Expr::Typed(Box::new(ast::Typed::ExecParam {
            register: *register,
            ty: ty.ty,
            collation: ty.collation,
        }))
    }

    /// Appends an assignment of `value` to `variable`. The value is converted
    /// to the type of the variable as [AssignKind::Variable] says, and
    /// `NEW.c` and `OLD.c` in it read the columns of the rows of the trigger.
    /// Fails if the value has a set-returning call.
    pub fn append_variable_assignment(
        &mut self,
        variable: BodyVariable,
        mut value: ast::Expr,
    ) -> Result<()> {
        self.assert_reachable();
        visit_expr_with_subqueries_mut(&mut value, &mut self.row_references())?;
        let Variable { name, ty, register } = &self.variables[variable.0];
        // As for a SELECT, the program builder records the function calls
        // and RAISE(ABORT) expressions that may abort.
        self.program.set_may_abort(false);
        let resolver = &self.resolver;
        let target = AssignTarget {
            column: name,
            ty: *ty,
            kind: AssignKind::Variable,
        };
        let value_reg = emit_typed_value(
            &mut self.program,
            resolver,
            self.connection,
            scalar_select(value, ast::Name::exact(name.clone())),
            "a value that a trigger assigns to a variable",
            |plan| resolver.typing.assign_query_value(plan, &target),
        )?;
        self.program.emit_insn(Insn::Copy {
            src_reg: value_reg,
            dst_reg: *register,
            extra_amount: 0,
        });
        self.may_abort |= self.program.may_abort();
        Ok(())
    }

    /// The type of `value` in the body, or None in a dialect without types.
    /// `NEW.c` and `OLD.c` in it read the columns of the rows of the trigger.
    /// This function only types the value, and adds no code to the body.
    pub fn value_type(&mut self, mut value: ast::Expr) -> Result<Option<ast::ValueType>> {
        visit_expr_with_subqueries_mut(&mut value, &mut self.row_references())?;
        let query = bind_query(
            scalar_select(value, ast::Name::exact_str("value")),
            &self.resolver,
            &mut self.program.binding(),
            QueryDestination::ResultRows,
            self.connection,
            &BindScope::default(),
            false,
        )?;
        // The value is not computed, so it needs no privilege. Example: a
        // variable of the type `t.a%TYPE`.
        self.resolver.required_permissions.take();
        Ok(match query.plan.result_value_types().as_deref() {
            Some([ty]) => Some(*ty),
            Some(types) => unreachable!("a query of one value has {} types", types.len()),
            None => None,
        })
    }

    /// Asserts that the code at the place of the next operation runs. The
    /// dialect writes no operation after the end of the code, because the
    /// operation would not run.
    fn assert_reachable(&self) {
        assert!(
            !self.ended,
            "an operation of {} after the end of the code of its body",
            match self.owner {
                BodyOwner::Trigger { trigger, .. } => format!("trigger \"{}\"", trigger.name),
                BodyOwner::Function { .. } => "a function".to_string(),
            }
        );
    }

    /// The rewrite of NEW and OLD in a statement or an expression of the body,
    /// for [visit_stmt_mut] and [visit_expr_with_subqueries_mut]: each
    /// expression that the walk visits, also in the WITH and RETURNING clauses
    /// and in subqueries, but not the conflict targets of an UPSERT. SQLite
    /// resolves a conflict target against the table that the INSERT writes
    /// before NEW and OLD, so `ON CONFLICT(new.x)` of an INSERT into a table
    /// named "new" names the column x of that table.
    ///
    /// FIXME(pg-triggers): core decides here which names read NEW and OLD,
    /// and rewrites them before the binder resolves the names of the
    /// statement. So a table of the statement that is named new or old does
    /// not come first: in `UPDATE new SET x = new.x + 1`, `new.x` reads the
    /// NEW row, where SQLite reads the column x of the table named new. In
    /// PostgreSQL, NEW and OLD of a PL/pgSQL trigger function are variables,
    /// which the column reference hooks of the parser resolve
    /// (plpgsql_pre_column_ref and plpgsql_post_column_ref in pl_comp.c). A
    /// method of the binder that each dialect implements will decide this.
    fn row_references(&mut self) -> impl FnMut(&mut ast::Expr) -> Result<()> + '_ {
        let (inputs, owner) = (&mut self.inputs, self.owner);
        move |expr| match owner {
            BodyOwner::Trigger { table, .. } => inputs.rewrite_row_reference(expr, table),
            BodyOwner::Function { .. } => Ok(()),
        }
    }

    /// The table of the trigger. The body of a function has none.
    pub fn table(&self) -> &'a BTreeTable {
        let BodyOwner::Trigger { table, .. } = self.owner else {
            unreachable!("the body of a function has no table")
        };
        table
    }

    /// The conflict resolution that the statements of the body take in place
    /// of their own, if any. An UPSERT that updates a row sets it.
    pub fn conflict_override(&self) -> Option<ast::ResolveType> {
        self.conflict_override
    }

    /// The attached database of the trigger, or None for a trigger in the
    /// main or the temp database.
    pub fn trigger_database(&self) -> Option<&ast::Name> {
        self.database.as_ref()
    }

    /// Records the volatility of the function of the body in its program.
    pub(super) fn set_volatility(&mut self, volatility: crate::dialect::FunctionVolatility) {
        self.program.function_volatility = Some(volatility);
    }

    /// Ends the body. This function is not inlined, so that its values are not
    /// in the frame of its caller, through which the compilation of nested
    /// triggers recurses (see [translate_inner]).
    #[inline(never)]
    pub(super) fn build(self: Box<Self>) -> Result<CompiledTriggerBody> {
        let Self {
            mut program,
            resolver,
            connection,
            inputs,
            assigned_new_columns,
            may_abort,
            ended,
            keeps_row,
            ..
        } = *self;
        program.epilogue(resolver.schema());
        // The flag of the program holds only the analysis of the last
        // operation, so the body gives the flag of all its operations.
        Ok(CompiledTriggerBody {
            subprogram: build_subprogram(program, may_abort, connection, "trigger subprogram")?,
            keeps_row: keeps_row || !ended,
            reads: RowReads(inputs.reads),
            assigned_new_columns,
        })
    }
}

/// What a body belongs to.
#[derive(Clone, Copy)]
enum BodyOwner<'a> {
    /// A trigger, and its table.
    Trigger {
        trigger: &'a Trigger,
        table: &'a Arc<BTreeTable>,
    },
    /// A function that a statement calls, with the type that it returns. The
    /// body gives its value back in the parameter `output`.
    Function {
        result: ast::ValueType,
        output: NonZero<usize>,
    },
}

/// An error that a trigger body raises (see [TriggerBodyBuilder::append_error]).
pub struct BodyError {
    /// The code of the error, which the dialect defines.
    pub code: &'static str,
    /// The texts of the error, in the order in which the body computes them.
    /// The message is one of them, and each field is there at most one time.
    pub texts: Vec<(ErrorField, Vec<TextPart>)>,
}

/// A text of an error of a trigger body ([BodyError]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ErrorField {
    Message,
    /// More about the error, apart from the message.
    Detail,
    /// What the user can do about the error.
    Hint,
}

/// A part of a text of an error of a trigger body ([BodyError]). The text is
/// the texts of its parts, one after the other.
#[derive(Debug, Clone)]
pub enum TextPart {
    Fixed(String),
    /// The text of the value of an expression, which the body computes when
    /// it raises the error: the output function of the type of the value
    /// writes it. `NEW.c` and `OLD.c` in the expression read the columns of
    /// the rows of the trigger.
    Value(ast::Expr, IfNull),
}

/// What a [TextPart::Value] whose value is NULL does.
#[derive(Debug, Clone, Copy)]
pub enum IfNull {
    /// The part has this text.
    Text(&'static str),
    /// The body raises the error with this code and message in place of its
    /// error, and does not compute the parts after this one.
    Fail {
        code: &'static str,
        message: &'static str,
    },
}

/// When a query of a body stops (see [TriggerBodyBuilder::append_query]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StopAfter {
    OneRow,
    /// The query runs until it is known that it has more than one row.
    TwoRows,
}

/// What [TriggerBodyBuilder::append_if_rows] tests.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RowTest {
    /// The query gave a row, or the statement changed one.
    HasRow,
    /// The query gave a second row.
    HasSecondRow,
}

/// The first row of a query of a body (see [TriggerBodyBuilder::append_query]).
pub struct QueryRow {
    /// An expression that reads each column of the row, with the type of the
    /// column. Each is NULL when the query gave no row.
    pub values: Vec<ast::Expr>,
    /// The registers that are NULL until the first and the second row.
    first: usize,
    second: usize,
}

/// A variable of a trigger body (see [TriggerBodyBuilder::declare_variable]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BodyVariable(usize);

/// A variable that a trigger body declares.
struct Variable {
    /// The name of the variable, which an error of an assignment shows.
    name: String,
    /// The type of the values of the variable.
    ty: ast::ValueType,
    /// The register of the body that holds the value of the variable.
    register: usize,
}

/// The checks of the privileges that a statement or an expression of a body
/// needs. They run each time before its code. The translation finds the
/// privileges, so the code comes first, and jumps to the checks and back.
struct PermissionChecks(Option<CheckLabels>);

struct CheckLabels {
    checks: BranchOffset,
    code: BranchOffset,
}

impl PermissionChecks {
    /// Starts the code of the statement. A superuser needs no privilege, so
    /// its code has no checks.
    fn start(program: &mut ProgramBuilder, resolver: &Resolver) -> Self {
        Self(resolver.role_is_not_superuser.then(|| {
            let (checks, code) = (program.allocate_label(), program.allocate_label());
            program.emit_insn(Insn::Goto { target_pc: checks });
            program.preassign_label_to_next_insn(code);
            CheckLabels { checks, code }
        }))
    }

    /// Ends the code of the statement.
    fn end(self, program: &mut ProgramBuilder, resolver: &Resolver) {
        let Some(CheckLabels { checks, code }) = self.0 else {
            return;
        };
        let end = program.allocate_label();
        program.emit_insn(Insn::Goto { target_pc: end });
        program.preassign_label_to_next_insn(checks);
        for relation in resolver.required_permissions.take() {
            program.emit_insn(Insn::CheckPermissions {
                relation: Box::new(relation),
            });
        }
        program.emit_insn(Insn::Goto { target_pc: code });
        program.preassign_label_to_next_insn(end);
    }
}

/// Compiles `select`, whose one column is a value of a trigger body that `what` names in an
/// error, into a new register. `convert` converts the value in the plan of the query with the
/// typer, as the dialect converts the value of an assignment to NEW or to a variable, or a
/// condition. Example: `NEW.n := '7'` stores 7 in an int4 column.
fn emit_typed_value(
    program: &mut ProgramBuilder,
    resolver: &Resolver,
    connection: &Arc<Connection>,
    select: ast::Select,
    what: &str,
    convert: impl FnOnce(&mut Plan) -> Result<()>,
) -> Result<usize> {
    let start = CodeStart::of(program);
    let reg = program.alloc_register();
    let checks = PermissionChecks::start(program, resolver);
    // The typer converts the value, so the binding keeps an untyped literal,
    // as for the source of an INSERT.
    let mut query = bind_query(
        select,
        resolver,
        &mut program.binding(),
        scalar_destination(reg),
        connection,
        &BindScope::default(),
        true,
    )?;
    refuse_set_returning_call(&query.plan, what)?;
    convert(&mut query.plan)?;
    compile_query(query, resolver, program, connection)?;
    checks.end(program, resolver);
    check_function_calls(program, start)?;
    Ok(reg)
}

/// Refuses a set-returning call, such as `generate_series(1, 3)`, in `plan`, the query of one
/// value of a trigger body that `what` names. The call gives the value one row for each row of
/// the call, in a scan that the binding adds to the query. The value has one row: PostgreSQL
/// gives NULL for no row, and fails for more than one row.
fn refuse_set_returning_call(plan: &Plan, what: &str) -> Result<()> {
    if let Plan::Select(plan) = plan {
        if !plan.joined_tables().is_empty() {
            return Err(crate::LimboError::NotSupported(format!(
                "a set-returning function in {what} is not supported"
            )));
        }
    }
    Ok(())
}

/// The SELECT of `value` without FROM, whose one result column has the name
/// `name`. A typed statement's result column needs a name. Nothing reads it.
fn scalar_select(value: ast::Expr, name: ast::Name) -> ast::Select {
    ast::Select {
        with: None,
        body: ast::SelectBody {
            select: ast::OneSelect::Select {
                distinctness: None,
                columns: vec![ast::ResultColumn::Expr(
                    Box::new(value),
                    Some(ast::As::ImplicitColumnName(name)),
                )],
                from: None,
                where_clause: None,
                group_by: None,
                window_clause: vec![],
            },
            compounds: vec![],
        },
        order_by: vec![],
        limit: None,
    }
}

/// The destination of a SELECT that computes one value into `reg`.
fn scalar_destination(reg: usize) -> QueryDestination {
    QueryDestination::RowValueSubqueryResult {
        result_reg_start: reg,
        num_regs: 1,
        row_count_reg: None,
    }
}

/// A compiled trigger body, the columns of NEW and OLD that it reads, and the
/// columns of NEW that it assigns. Only [TriggerBodyBuilder::build] makes one.
pub(super) struct CompiledTriggerBody {
    subprogram: BuiltSubprogram,
    /// Whether the firing statement can go on with its row after the body. It
    /// does not when each path of the body skips the row.
    keeps_row: bool,
    /// The columns of NEW and OLD that the body reads: its inputs.
    reads: RowReads,
    /// The columns of NEW that the body assigns: its outputs.
    assigned_new_columns: ColumnMask,
}

impl CompiledTriggerBody {
    pub(super) fn subprogram(&self) -> &BuiltSubprogram {
        &self.subprogram
    }

    pub(super) fn keeps_row(&self) -> bool {
        self.keeps_row
    }

    pub(super) fn into_subprogram(self) -> BuiltSubprogram {
        self.subprogram
    }

    pub(super) fn reads(&self) -> &RowReads {
        &self.reads
    }

    pub(super) fn assigned_new_columns(&self) -> &ColumnMask {
        &self.assigned_new_columns
    }
}

/// The columns of the NEW and OLD rows that a trigger body reads: its
/// inputs. The body reads the first of them as parameter 1, the second as
/// parameter 2, and so on.
pub(super) struct RowReads(Vec<RowColumn>);

impl RowReads {
    pub(super) fn iter(&self) -> impl Iterator<Item = &RowColumn> {
        self.0.iter()
    }
}

/// A column of the NEW or OLD row of a trigger, or the rowid of the row.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct RowColumn {
    pub(super) row: TriggerRow,
    /// The index of the column in the table, or the number of columns of the
    /// table for the rowid: the place of its register among the registers of
    /// the row.
    pub(super) slot: usize,
}

/// Gives a parameter to each column of NEW and OLD that the body reads, the
/// first time the body reads it.
struct BodyInputs {
    /// For each slot of NEW (see [RowColumn::slot]), its parameter, or None
    /// before the body reads it. None if the trigger has no NEW row.
    new: Option<Vec<Option<NonZero<usize>>>>,
    /// The same for OLD.
    old: Option<Vec<Option<NonZero<usize>>>>,
    /// The column that each parameter reads, in the order of the parameters.
    reads: Vec<RowColumn>,
}

impl BodyInputs {
    fn new(table: &BTreeTable, has_new: bool, has_old: bool) -> Self {
        // One slot for each column, then one for the rowid.
        let slots = || vec![None; table.columns().len() + 1];
        Self {
            new: has_new.then(slots),
            old: has_old.then(slots),
            reads: Vec::new(),
        }
    }

    fn has_row(&self, row: TriggerRow) -> bool {
        match row {
            TriggerRow::New => self.new.is_some(),
            TriggerRow::Old => self.old.is_some(),
        }
    }

    /// The parameter for a column of `row`, or for its rowid when `column` is
    /// None. Gives the parameter on the first read.
    fn param(&mut self, row: TriggerRow, column: Option<usize>) -> NonZero<usize> {
        let params = match row {
            TriggerRow::New => self.new.as_mut(),
            TriggerRow::Old => self.old.as_mut(),
        }
        .expect("the body reads only a row that the trigger has");
        let slot = column.unwrap_or(params.len() - 1);
        *params[slot].get_or_insert_with(|| {
            self.reads.push(RowColumn { row, slot });
            NonZero::new(self.reads.len()).expect("a parameter number starts at 1")
        })
    }

    /// Rewrites `e` into a parameter if it reads a column of NEW or OLD. The
    /// walk over the statement visits the expressions in `e`.
    fn rewrite_row_reference(&mut self, e: &mut ast::Expr, table: &BTreeTable) -> Result<()> {
        let (Expr::Qualified(ns, col) | Expr::DoublyQualified(_, ns, col)) = e else {
            return Ok(());
        };
        // Any other qualifier than NEW and OLD names a table of the statement,
        // which the binding of the statement finds.
        let Some((row, column)) = resolve_row_reference(table, ns, col, |row| self.has_row(row))?
        else {
            return Ok(());
        };
        *e = match column {
            Some((idx, col_def)) => {
                // A rowid alias column reads the rowid parameter.
                let index = self.param(row, (!col_def.is_rowid_alias()).then_some(idx));
                match col_def.value_type() {
                    Some(value_type) => typed_parameter(index, value_type),
                    None => parameter_from_index(index, Some(col_def)),
                }
            }
            None => parameter_from_index(self.param(row, None), None),
        };
        Ok(())
    }
}

/// The parameter that stands for NEW.x or OLD.x of the typed column x, with the column's type.
fn typed_parameter(index: NonZero<usize>, value_type: ast::ValueType) -> Expr {
    let parameter_index = std::num::NonZeroU32::try_from(index)
        .expect("trigger parameter index must fit into NonZeroU32");
    Expr::Parameter(ast::Parameter::for_typed_column(
        parameter_index,
        ast::DialectType::plain(value_type.ty.id),
    ))
}

/// The parameter that stands for NEW.x or OLD.x. It carries the collation of
/// column x, and marks the rowid and its INTEGER PRIMARY KEY alias, which have
/// INTEGER affinity as in SQLite. None for the rowid.
fn parameter_from_index(index: NonZero<usize>, column: Option<&Column>) -> Expr {
    let parameter_index = std::num::NonZeroU32::try_from(index)
        .expect("trigger parameter index must fit into NonZeroU32");
    match column {
        Some(column) => {
            let collation = column_collation(column).map(|collation| collation.name());
            Expr::Parameter(ast::Parameter::for_column(
                parameter_index,
                collation.as_deref(),
                column.is_rowid_alias(),
            ))
        }
        None => Expr::Parameter(ast::Parameter::for_column(parameter_index, None, true)),
    }
}
