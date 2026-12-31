//! The calls of functions whose body is a list of statements.
//!
//! Each call runs the body as a subprogram, as a trigger that fires runs its
//! body. A statement compiles the body of a function one time for its calls.

use std::collections::BTreeSet;

use crate::ast;
use crate::namespace::NamespaceRef;
use crate::schema::BTreeTable;
use crate::security::permission::RelationPermissions;
use crate::sync::Arc;
use crate::translate::emitter::Resolver;
use crate::translate::subprogram::{emit_subprogram_call, BuiltSubprogram};
use crate::translate::ProgramBuilder;
use crate::vdbe::builder::CursorType;
use crate::vdbe::insn::{Insn, Subprogram};
use crate::vdbe::PreparedProgram;
use crate::{LimboError, Result, MAIN_DB_ID};

use super::{RoleId, TriggerBodies, TriggerBodyBuilder};

/// A call of a function, as the body of the function depends on it.
#[derive(Clone, PartialEq, Eq)]
pub(in crate::translate) struct FunctionCall {
    pub(in crate::translate) function: ast::FunctionId,
    /// The types of the arguments, which the typer converted to the types of
    /// the parameters.
    pub(in crate::translate) arguments: Vec<ast::ValueType>,
    pub(in crate::translate) input_collation: ast::CollationId,
}

/// The bodies of the functions that one top-level statement calls.
#[derive(Default)]
pub(super) struct FunctionBodies {
    compiled: Vec<(FunctionKey, Arc<BuiltSubprogram>)>,
    /// The functions whose bodies are being compiled, the innermost last.
    being_compiled: Vec<ast::FunctionId>,
    /// Whether the statement that the resolver compiles now writes a table.
    statement_writes: bool,
    /// The privileges that the bodies need and that the list of the statement
    /// does not have (see [TriggerBodyBuilder::take_own_permissions]).
    permissions: Vec<RelationPermissions>,
}

/// What the body of a function depends on: the call, and the role and the
/// search order of the resolver that compiles the call.
#[derive(Clone, PartialEq, Eq)]
struct FunctionKey {
    call: FunctionCall,
    role: RoleId,
    search_order: Vec<NamespaceRef>,
}

/// Emits `call`, whose arguments are in the registers from `start_reg` on,
/// and puts the value that the function returns into `dest`.
#[inline(never)]
pub(in crate::translate) fn emit_function_call(
    program: &mut ProgramBuilder,
    resolver: &Resolver,
    call: FunctionCall,
    start_reg: usize,
    dest: usize,
) -> Result<()> {
    let arguments = start_reg..start_reg + call.arguments.len();
    let info = resolver.catalog.typer().function_info(call.function);
    let bodies = &resolver.fork_shared.trigger_bodies;
    let body = body_of(resolver, call)?;
    // FIXME(pg-snapshot): a function that is not VOLATILE reads the tables as
    // the statement that calls it found them. A subprogram also reads the
    // rows that the statement wrote. A read of the snapshot of the statement
    // replaces this refusal.
    if info.volatility != crate::dialect::FunctionVolatility::Volatile
        && bodies.0.borrow().functions.statement_writes
        && body.reads_a_database()
    {
        return Err(LimboError::NotSupported(
            "a call of a STABLE or IMMUTABLE function that reads a table, in a statement that \
             writes a table, is not supported"
                .to_string(),
        ));
    }
    let end = program.allocate_label();
    if info.strict {
        program.emit_null(dest, None);
        for reg in arguments.clone() {
            program.emit_insn(Insn::IsNull {
                reg,
                target_pc: end,
            });
        }
    }
    let parameters = arguments.chain([dest]).collect();
    // The body of a function skips no row, so it never jumps to `end`.
    emit_subprogram_call(program, resolver, &body, parameters, end)?;
    program.preassign_label_to_next_insn(end);
    Ok(())
}

/// The body of the function of `call`. Compiles the body if the statement has
/// no body for it yet.
fn body_of(resolver: &Resolver, call: FunctionCall) -> Result<Arc<BuiltSubprogram>> {
    let bodies = &resolver.fork_shared.trigger_bodies;
    let key = FunctionKey {
        call,
        role: resolver.row_security_role,
        search_order: resolver.catalog.search_order().to_vec(),
    };
    let function = key.call.function;
    {
        let mut state = bodies.0.borrow_mut();
        let functions = &mut state.functions;
        if let Some((_, body)) = functions.compiled.iter().find(|(known, _)| *known == key) {
            return Ok(body.clone());
        }
        // FIXME(pg-plpgsql): a call of a function in its own body needs the
        // program of the body before the program exists.
        if functions.being_compiled.contains(&function) {
            return Err(LimboError::NotSupported(
                "a function that calls itself, directly or through another function or a \
                 trigger, is not supported"
                    .to_string(),
            ));
        }
        functions.being_compiled.push(function);
    }
    let body = compile_body(resolver, &key.call);
    let mut state = bodies.0.borrow_mut();
    state.functions.being_compiled.pop();
    let body = Arc::new(body?);
    // A body that the statement compiles inside a trigger or a foreign key
    // action can hold a call that is correct only there (see
    // CompiledBody::pending_calls), so the statement keeps it only outside.
    if state.being_compiled.is_empty() && state.fk_actions == 0 {
        state.functions.compiled.push((key, body.clone()));
    }
    Ok(body)
}

/// Compiles the body of the function of `call`. The dialect writes the
/// statements of the function into it.
fn compile_body(resolver: &Resolver, call: &FunctionCall) -> Result<BuiltSubprogram> {
    let bodies = &resolver.fork_shared.trigger_bodies;
    let settings = bodies.settings();
    let depth = bodies.nested_depth()?;
    let info = resolver.catalog.typer().function_info(call.function);
    let function_settings = resolver.with_schema(MAIN_DB_ID, |schema| {
        resolver
            .catalog
            .dialect
            .function_settings(schema, call.function)
    });
    let mut builder = TriggerBodyBuilder::new_for_function(
        resolver,
        &settings,
        call,
        info.result,
        &function_settings,
        depth,
    )?;
    // Each expression of a VOLATILE function reads what the statement wrote
    // before it, so for a function that it calls, no statement writes.
    let callers_writes = bodies.0.borrow().functions.statement_writes;
    let writes = callers_writes && info.volatility != crate::dialect::FunctionVolatility::Volatile;
    bodies.with_statement_writes(writes, || {
        bodies.with_program_depth(depth, || {
            resolver.with_schema(MAIN_DB_ID, |schema| {
                resolver
                    .catalog
                    .dialect
                    .compile_function_body(schema, call.function, &mut builder)
            })
        })
    })?;
    builder.set_volatility(info.volatility);
    let permissions = builder.take_own_permissions(&function_settings);
    bodies
        .0
        .borrow_mut()
        .functions
        .permissions
        .extend(permissions);
    builder.build().map(|body| body.into_subprogram())
}

/// The place in a program where the code of a statement starts.
#[derive(Clone, Copy)]
pub(in crate::translate) struct CodeStart {
    insns: usize,
    cursors: usize,
}

impl CodeStart {
    pub(in crate::translate) fn of(program: &ProgramBuilder) -> Self {
        Self {
            insns: program.insns.len(),
            cursors: program.cursor_ref.len(),
        }
    }
}

/// Fails when the statement whose code is the code of `program` from `start`
/// on calls a function that writes a table that the statement also uses,
/// itself or through a function that is not VOLATILE.
// FIXME(pg-snapshot): in PostgreSQL, the statement does not see the rows that
// the function writes, and each cursor keeps its place. Cursors that read the
// snapshot of the statement replace this refusal.
pub(in crate::translate) fn check_function_calls(
    program: &ProgramBuilder,
    start: CodeStart,
) -> Result<()> {
    let mut written = BTreeSet::new();
    let mut used = BTreeSet::new();
    for insn in &program.insns[start.insns..] {
        let Insn::Program {
            program: Subprogram::PreparedProgram(callee),
            ..
        } = insn
        else {
            continue;
        };
        let Some(volatility) = callee.function_volatility else {
            continue;
        };
        add_written_tables(callee, &mut written);
        if volatility != crate::dialect::FunctionVolatility::Volatile {
            add_used_tables(callee, &mut used);
        }
    }
    if written.is_empty() {
        return Ok(());
    }
    used.extend(
        program.cursor_ref[start.cursors..]
            .iter()
            .filter_map(|(_, cursor)| table_of(cursor)),
    );
    match written.intersection(&used).next() {
        Some(table) => Err(LimboError::NotSupported(format!(
            "a call of a function that writes the table {table}, in a statement that uses the \
             table, is not supported"
        ))),
        None => Ok(()),
    }
}

/// Whether `program` writes `table`, itself or in a program that it runs.
pub(super) fn writes_table(program: &PreparedProgram, table: &BTreeTable) -> bool {
    let mut tables = BTreeSet::new();
    add_written_tables(program, &mut tables);
    tables.contains(table.name.as_str())
}

/// Adds to `tables` the tables that `program` writes, also in the programs
/// that it runs.
fn add_written_tables(program: &PreparedProgram, tables: &mut BTreeSet<String>) {
    for insn in &program.insns {
        match insn {
            Insn::OpenWrite { cursor_id, .. } => {
                tables.extend(table_of(&program.cursor_ref[*cursor_id].1));
            }
            Insn::Program {
                program: Subprogram::PreparedProgram(callee),
                ..
            } => add_written_tables(callee, tables),
            _ => {}
        }
    }
}

/// Adds to `tables` the tables that `program` opens, also in the programs
/// that it runs.
fn add_used_tables(program: &PreparedProgram, tables: &mut BTreeSet<String>) {
    tables.extend(
        program
            .cursor_ref
            .iter()
            .filter_map(|(_, cursor)| table_of(cursor)),
    );
    for insn in &program.insns {
        if let Insn::Program {
            program: Subprogram::PreparedProgram(callee),
            ..
        } = insn
        {
            add_used_tables(callee, tables);
        }
    }
}

/// The name of the table of the main database that `cursor` reads or writes.
fn table_of(cursor: &CursorType) -> Option<String> {
    match cursor {
        CursorType::BTreeTable(table) => Some(table.name.as_str().to_string()),
        CursorType::BTreeIndex(index) => Some(index.table_name.to_string()),
        _ => None,
    }
}

impl TriggerBodies {
    /// The privileges that the bodies of functions need and that the list of
    /// the statement does not have.
    pub(in crate::translate) fn take_function_permissions(&self) -> Vec<RelationPermissions> {
        std::mem::take(&mut self.0.borrow_mut().functions.permissions)
    }

    /// Runs `compile`, which compiles a statement that writes a table if
    /// `writes`, and gives its result.
    #[inline(always)]
    pub(in crate::translate) fn with_statement_writes<T>(
        &self,
        writes: bool,
        compile: impl FnOnce() -> T,
    ) -> T {
        let callers =
            std::mem::replace(&mut self.0.borrow_mut().functions.statement_writes, writes);
        let result = compile();
        self.0.borrow_mut().functions.statement_writes = callers;
        result
    }
}
