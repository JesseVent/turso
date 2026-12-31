//! Functions in PL/pgSQL: trigger functions, and functions that a statement calls.
//!
//! The PL/pgSQL compiler of PostgreSQL in libpg_query gives the parse tree of
//! a function, which the parser keeps in `FunctionBody::Plpgsql`. This module
//! decides from the tree which bodies tursopg can run. It also writes the body
//! of a trigger that executes a trigger function, and the body of a function
//! that a statement calls, into the [`TriggerBodyBuilder`] of core, with the
//! public methods of the builder.
//!
//! tursopg runs a body of blocks, which can declare variables, of
//! assignments to variables and to columns of NEW, such as
//! `NEW.b := NEW.a * 10`, of IF, CASE and RAISE EXCEPTION statements, of
//! SELECT INTO, PERFORM, INSERT, UPDATE and DELETE statements, and of
//! `RETURN NEW`, `RETURN OLD` and `RETURN NULL` statements, without an
//! EXCEPTION section. A function that a statement calls has no NEW and OLD,
//! and returns the value of an expression. CREATE FUNCTION refuses the other bodies with
//! feature_not_supported.

use serde_json::Value;
use turso_core::ast::{self, TriggerEvent, TriggerTime};
use turso_core::schema::{BTreeTable, Column, Trigger};
use turso_core::trigger_body::{
    BodyError, BodyVariable, ErrorField, IfNull, RowTest, StopAfter, TextPart, TriggerBodyBuilder,
};
use turso_core::{LimboError, Result};
use turso_pg_parser::errcodes::{
    ERRCODE_CASE_NOT_FOUND, ERRCODE_FEATURE_NOT_SUPPORTED, ERRCODE_NO_DATA_FOUND,
    ERRCODE_NULL_VALUE_NOT_ALLOWED, ERRCODE_RAISE_EXCEPTION, ERRCODE_SYNTAX_ERROR,
    ERRCODE_S_R_E_FUNCTION_EXECUTED_NO_RETURN_STATEMENT, ERRCODE_TOO_MANY_ROWS,
    ERRCODE_UNDEFINED_COLUMN, ERRCODE_UNDEFINED_PARAMETER,
};
use turso_pg_parser::pg_query::protobuf::node::Node;
use turso_pg_parser::pg_query::protobuf::p_lpg_sql_datum::Node as Datum;
use turso_pg_parser::pg_query::protobuf::p_lpg_sql_stmt::Node as StatementNode;
use turso_pg_parser::pg_query::protobuf::{
    Node as Tree, PLpgSqlCaseWhen, PLpgSqlExpr, PLpgSqlFunction, PLpgSqlPromiseType,
    PLpgSqlRaiseOptionType, PLpgSqlStmt, PLpgSqlStmtAssign, PLpgSqlStmtBlock, PLpgSqlStmtCase,
    PLpgSqlStmtExecsql, PLpgSqlStmtIf, PLpgSqlStmtRaise, PLpgSqlStmtReturn, PLpgSqlVar,
};
use turso_pg_parser::translator::{is_system_column, FunctionVolatility, SqlFunctionParameter};

use crate::error::{not_supported, sql_parse_error, sqlstate_error};
use expression::{Expression, VariableRead};

/// A trigger function in the form that tursopg runs: the statements of its
/// body. This is the compiled form of a trigger function, which the
/// definition of the function keeps.
#[derive(Debug, Clone)]
pub(crate) struct TriggerFunction {
    name: String,
    body: Vec<Statement>,
    /// The TG_ variables that the body assigns. The body keeps each in a
    /// variable, whose value is the value of the TG_ variable when the body
    /// starts.
    assigned_trigger_variables: Vec<AssignedTriggerVariable>,
    /// The number of the datum of FOUND, when the body reads it.
    found: Option<i32>,
}

/// A function that a statement calls, in the form that tursopg runs.
#[derive(Debug, Clone)]
pub(crate) struct CalledFunction {
    name: String,
    body: Vec<Statement>,
    /// The number of the datum of each parameter (see [Variable::dno]).
    parameters: Vec<i32>,
    /// The names that read each parameter, such as `x`, `f.x` and `$1`, with
    /// the position of the parameter.
    names: Vec<(Vec<String>, usize)>,
    returns_void: bool,
    volatility: FunctionVolatility,
    /// The number of the datum of FOUND, when the body reads it.
    found: Option<i32>,
}

/// A TG_ variable that the body of a trigger function assigns.
#[derive(Debug, Clone)]
struct AssignedTriggerVariable {
    /// The number of the datum of the variable (see [Variable::dno]).
    dno: i32,
    name: String,
    /// The name of the type of the variable in pg_catalog.
    type_name: String,
    /// The promise of the variable, which names its value.
    promise: PLpgSqlPromiseType,
}

/// A statement of a trigger function that tursopg runs.
#[derive(Debug, Clone)]
enum Statement {
    Assign(Assignment),
    AssignVariable(VariableAssignment),
    /// A RETURN, which ends the function with a row.
    Return(ReturnedRow),
    /// A RETURN of a function that a statement calls, which ends the function
    /// with a value. None in a function that returns void.
    ReturnValue(Option<Expression>),
    If(If),
    Case(Case),
    /// A RAISE EXCEPTION, which ends the function with an error.
    Raise(Raise),
    /// The end of a CASE without ELSE when no WHEN part matches, which ends
    /// the function with the error 20000.
    CaseNotFound,
    /// A SELECT without INTO, which ends the function with the error 42601.
    NoDestination,
    Block(Block),
    Query(Query),
}

impl Statement {
    /// Whether the function ends at this statement on each path through it,
    /// so that no statement after it runs.
    fn ends(&self) -> bool {
        match self {
            Self::Assign(_) | Self::AssignVariable(_) | Self::Query(_) => false,
            Self::Return(_)
            | Self::ReturnValue(_)
            | Self::Raise(_)
            | Self::CaseNotFound
            | Self::NoDestination => true,
            Self::Block(block) => ends(&block.body),
            Self::If(stmt) => {
                stmt.branches.iter().all(|(_, body)| ends(body)) && ends(&stmt.otherwise)
            }
            Self::Case(stmt) => {
                stmt.branches.iter().all(|(_, body)| ends(body)) && ends(&stmt.otherwise)
            }
        }
    }
}

/// Whether the function ends at the end of `statements`, the statements of
/// a list that run. A list that ends keeps no statement after the one that
/// ends it.
fn ends(statements: &[Statement]) -> bool {
    statements.last().is_some_and(Statement::ends)
}

/// The row that a RETURN of a trigger function returns to the statement that
/// fires its trigger.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ReturnedRow {
    New,
    Old,
    Null,
}

/// An assignment `NEW.column := value` in the body of a trigger function.
#[derive(Debug, Clone)]
struct Assignment {
    /// The field of NEW that the assignment sets. It names a column of the
    /// table of the trigger.
    column: String,
    value: Expression,
}

/// An assignment `x := value` to a variable that a block declares.
#[derive(Debug, Clone)]
struct VariableAssignment {
    /// The number of the datum of the variable (see [Variable::dno]).
    dno: i32,
    /// The name of the variable, which an error names.
    name: String,
    value: Expression,
    /// Whether the variable is declared NOT NULL.
    not_null: bool,
}

/// A block of a trigger function: the variables that its DECLARE section
/// declares, and its statements. The body of the function is a block.
#[derive(Debug, Clone)]
struct Block {
    /// The label of the block, or an empty string.
    label: String,
    variables: Vec<Variable>,
    body: Vec<Statement>,
}

/// A variable that the DECLARE section of a block declares.
#[derive(Debug, Clone)]
struct Variable {
    /// The number of the datum of the variable in the tree of the PL/pgSQL
    /// compiler. An expression or an assignment names the variable with it.
    dno: i32,
    name: String,
    ty: VariableType,
    /// The value of the variable when the block starts. Without it, the
    /// variable is NULL.
    default: Option<Expression>,
    /// Whether the variable is declared NOT NULL.
    not_null: bool,
}

/// An SQL statement of a body: a SELECT INTO, a PERFORM, or an INSERT, UPDATE
/// or DELETE.
#[derive(Debug, Clone)]
struct Query {
    statement: ast::Stmt,
    /// What the statement reads, for the checks of a trigger body.
    reads: Expression,
    /// The targets of INTO. None without INTO.
    into: Option<Vec<IntoTarget>>,
    /// Whether INTO has STRICT: no row is an error, and so is a second row.
    strict: bool,
}

/// A target of INTO.
#[derive(Debug, Clone)]
enum IntoTarget {
    Variable {
        /// The number of the datum of the variable (see [Variable::dno]).
        dno: i32,
        name: String,
        not_null: bool,
    },
    /// The field `column` of NEW.
    New { column: String },
}

/// An IF statement, with its ELSIF and ELSE parts.
#[derive(Debug, Clone)]
struct If {
    /// The condition and the statements of IF, then those of each ELSIF.
    branches: Vec<(Expression, Vec<Statement>)>,
    /// The statements of ELSE. An IF without ELSE has none.
    otherwise: Vec<Statement>,
}

/// A simple CASE statement, as `CASE x WHEN 1, 2 THEN ... END CASE`: the
/// statements of the first WHEN part with a value equal to the selector x
/// run. A searched CASE, as `CASE WHEN x > 1 THEN ...`, is an [If].
#[derive(Debug, Clone)]
struct Case {
    /// The name of the variable that holds the selector, which the PL/pgSQL
    /// compiler gives.
    variable: String,
    selector: Expression,
    /// The values and the statements of each WHEN part.
    branches: Vec<(WhenValues<Expression>, Vec<Statement>)>,
    /// The statements of ELSE. Without ELSE, a [Statement::CaseNotFound].
    otherwise: Vec<Statement>,
}

/// The values of a WHEN part of a simple CASE, as expressions of type `E`.
#[derive(Debug, Clone)]
enum WhenValues<E> {
    /// A list of values, as in `WHEN 1, 2`.
    List(Vec<E>),
    /// One query in parentheses, as in `WHEN (SELECT a FROM t)`, whose rows
    /// are the values. The expression is the query as a subquery. Boxed,
    /// because an expression is large.
    Query(Box<E>),
}

/// A RAISE EXCEPTION statement: the texts of its error, in the order in
/// which PL/pgSQL computes them. The message of the format comes first, then
/// the options of USING.
#[derive(Debug, Clone)]
struct Raise {
    texts: Vec<(ErrorField, Vec<RaisePart>)>,
}

/// A part of a text of a RAISE EXCEPTION.
#[derive(Debug, Clone)]
enum RaisePart {
    /// A text of the format.
    Text(String),
    /// A parameter of the format, in the place of a `%`.
    Parameter(Expression),
    /// The value of an option of USING.
    Option(Expression),
}

/// The value of each TG_ variable of a trigger: what the trigger, its table
/// and its arguments are when tursopg prepares the statement that fires the
/// trigger.
pub(crate) struct TriggerValues<'a> {
    pub(crate) trigger: &'a Trigger,
    /// The arguments that the trigger gives the function, `tgargs`.
    pub(crate) arguments: &'a [String],
    pub(crate) table_oid: i64,
    /// The name of the table in its schema.
    pub(crate) table_name: &'a str,
    pub(crate) schema_name: &'a str,
}

/// The type of a variable that a block declares.
#[derive(Debug, Clone)]
enum VariableType {
    /// The type with this name in pg_catalog, as the PL/pgSQL compiler gives
    /// it, such as int4 or _text.
    Named(String),
    /// `x%TYPE`: the type of the variable with this datum.
    OfVariable(i32),
    /// `t.c%TYPE`: the type of the column `column` of the table `table`,
    /// whose name can have a schema.
    OfColumn { table: Vec<String>, column: String },
}

/// What the statements of a body read when tursopg writes them: the trigger,
/// and the variables that the blocks around the statements declare.
#[derive(Clone)]
struct BodyScope<'a> {
    /// None for a function that a statement calls.
    trigger: Option<TriggerScope<'a>>,
    /// The number of the datum of each variable (see [Variable::dno]), the
    /// variable of the body that holds its value, and the expression that
    /// reads it.
    variables: Vec<(i32, BodyVariable, ast::Expr)>,
    /// The names that read each variable in a query, with the expression that
    /// reads it. A later name hides an earlier one.
    names: Vec<(Vec<String>, ast::Expr)>,
    /// The variable that holds FOUND, when the body reads it.
    found: Option<BodyVariable>,
}

/// What the body of a trigger reads: the volatility of its function, the
/// values of the TG_ variables, and the table of the trigger.
#[derive(Clone, Copy)]
struct TriggerScope<'a> {
    volatility: FunctionVolatility,
    values: &'a TriggerValues<'a>,
    table: &'a BTreeTable,
}

impl<'a> BodyScope<'a> {
    /// The trigger of the body of a trigger function.
    fn trigger(&self) -> TriggerScope<'a> {
        self.trigger
            .expect("only the body of a trigger function reads the trigger")
    }

    /// The variable of the body and the expression that read the variable
    /// with the datum `dno`.
    fn variable(&self, dno: i32) -> (BodyVariable, &ast::Expr) {
        let (_, variable, read) = self
            .variables
            .iter()
            .find(|(variable, ..)| *variable == dno)
            .expect("the compiler finds a variable in the blocks around its use");
        (*variable, read)
    }
}

/// A field of the NEW or the OLD row of a trigger function, such as `NEW.a`.
#[derive(Debug, Clone)]
struct RowField {
    row: Row,
    field: String,
    /// Whether the PL/pgSQL compiler made a datum for the field. It makes
    /// none for a field whose name is a reserved word of PL/pgSQL, such as
    /// `NEW.to`, unless the function also writes the name in quotes.
    /// PostgreSQL then does not find the field.
    has_datum: bool,
}

/// The NEW or the OLD row of a trigger function.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Row {
    New,
    Old,
}

impl Row {
    /// The name of the variable of the row, as PostgreSQL writes it in an
    /// error message.
    fn name(self) -> &'static str {
        match self {
            Self::New => "new",
            Self::Old => "old",
        }
    }
}

/// Writes into `builder` the body of the trigger of `values`, whose function
/// is `function`, with the volatility `volatility`. In PostgreSQL, OLD is
/// NULL in an INSERT trigger, and NEW is NULL in a DELETE trigger.
pub(crate) fn write_trigger_body(
    function: &TriggerFunction,
    volatility: FunctionVolatility,
    values: &TriggerValues<'_>,
    builder: &mut TriggerBodyBuilder<'_>,
) -> Result<()> {
    // The value that an AFTER trigger returns does not change the row.
    assert!(
        values.trigger.time == TriggerTime::Before,
        "tursopg stores only BEFORE triggers in pg_trigger"
    );
    // The value of TG_LEVEL is ROW (see Expression::checked).
    assert!(
        values.trigger.for_each_row(),
        "tursopg stores only triggers for each row in pg_trigger"
    );
    let mut scope = BodyScope {
        trigger: Some(TriggerScope {
            volatility,
            values,
            table: builder.table(),
        }),
        variables: Vec::new(),
        names: Vec::new(),
        found: None,
    };
    declare_found(&function.name, function.found, &mut scope, builder)?;
    for variable in &function.assigned_trigger_variables {
        let ty = variable_type(&variable.type_name, builder)?;
        let body_variable = builder.declare_variable(&variable.name, ty);
        let value = expression::trigger_variable_value(variable.promise, values)?;
        builder.append_variable_assignment(body_variable, value)?;
        let read = builder.variable(body_variable);
        push_function_variable(&function.name, &variable.name, &read, &mut scope);
        scope.variables.push((variable.dno, body_variable, read));
    }
    write_statements(&function.body, &scope, builder)?;
    // PostgreSQL accepts a body that can get to its end without RETURN, and
    // fails when a row gets there.
    if !ends(&function.body) {
        let message = "control reached end of trigger procedure without RETURN";
        append_no_return_error(message, builder)?;
    }
    Ok(())
}

/// Appends to `builder` the error `message` of a body that gets to its end
/// without RETURN.
fn append_no_return_error(message: &str, builder: &mut TriggerBodyBuilder<'_>) -> Result<()> {
    builder.append_error(BodyError {
        code: ERRCODE_S_R_E_FUNCTION_EXECUTED_NO_RETURN_STATEMENT,
        texts: vec![(
            ErrorField::Message,
            vec![TextPart::Fixed(message.to_string())],
        )],
    })
}

/// Writes into `builder` the body of `function`, which a statement calls.
pub(crate) fn write_function_body(
    function: &CalledFunction,
    builder: &mut TriggerBodyBuilder<'_>,
) -> Result<()> {
    let variables = function
        .parameters
        .iter()
        .enumerate()
        .map(|(position, dno)| {
            let variable = builder.parameter(position);
            (*dno, variable, builder.variable(variable))
        })
        .collect();
    let names = function
        .names
        .iter()
        .map(|(names, position)| {
            (
                names.clone(),
                builder.variable(builder.parameter(*position)),
            )
        })
        .collect();
    let mut scope = BodyScope {
        trigger: None,
        variables,
        names,
        found: None,
    };
    declare_found(&function.name, function.found, &mut scope, builder)?;
    if function.volatility != FunctionVolatility::Volatile {
        if let Some(command) = first_write(&function.body) {
            return Err(sqlstate_error(
                ERRCODE_FEATURE_NOT_SUPPORTED,
                format!("{command} is not allowed in a non-volatile function"),
                None,
            ));
        }
    }
    write_statements(&function.body, &scope, builder)?;
    if ends(&function.body) {
        return Ok(());
    }
    if function.returns_void {
        return write_return_value(None, &scope, builder);
    }
    append_no_return_error("control reached end of function without RETURN", builder)
}

/// Declares FOUND, whose datum has the number `found`, in `scope`. It is
/// false when the body starts.
fn declare_found(
    function_name: &str,
    found: Option<i32>,
    scope: &mut BodyScope<'_>,
    builder: &mut TriggerBodyBuilder<'_>,
) -> Result<()> {
    let Some(dno) = found else {
        return Ok(());
    };
    let ty = variable_type("bool", builder)?;
    let variable = builder.declare_variable("found", ty);
    builder.append_variable_assignment(variable, boolean(false)?)?;
    let read = builder.variable(variable);
    push_function_variable(function_name, "found", &read, scope);
    scope.variables.push((dno, variable, read));
    scope.found = Some(variable);
    Ok(())
}

/// Adds to `scope` the names that read a variable that PL/pgSQL gives the
/// function `function_name`, such as FOUND: PL/pgSQL finds it in a block with
/// the name of the function as its label.
fn push_function_variable(
    function_name: &str,
    name: &str,
    read: &ast::Expr,
    scope: &mut BodyScope<'_>,
) {
    let name = name.to_string();
    scope.names.push((vec![name.clone()], read.clone()));
    scope
        .names
        .push((vec![function_name.to_string(), name], read.clone()));
}

/// The constant `value`.
fn boolean(value: bool) -> Result<ast::Expr> {
    turso_pg_parser::translator::PostgreSQLTranslator::new()
        .translate_function_body(&format!("SELECT {value}"))
        .map_err(sql_parse_error)
}

/// The command of the first statement in `statements` that changes rows, as
/// PostgreSQL names it.
fn first_write(statements: &[Statement]) -> Option<&'static str> {
    statements.iter().find_map(|statement| match statement {
        Statement::Query(query) => match query.statement {
            ast::Stmt::Insert { .. } => Some("INSERT"),
            ast::Stmt::Update(_) => Some("UPDATE"),
            ast::Stmt::Delete { .. } => Some("DELETE"),
            _ => None,
        },
        Statement::Block(block) => first_write(&block.body),
        Statement::If(stmt) => stmt
            .branches
            .iter()
            .find_map(|(_, body)| first_write(body))
            .or_else(|| first_write(&stmt.otherwise)),
        Statement::Case(stmt) => stmt
            .branches
            .iter()
            .find_map(|(_, body)| first_write(body))
            .or_else(|| first_write(&stmt.otherwise)),
        _ => None,
    })
}

/// Writes a RETURN of `value` into `builder`, a body in `scope`. A function
/// that returns void gives a value of the type void, which is not NULL.
fn write_return_value(
    value: Option<&Expression>,
    scope: &BodyScope<'_>,
    builder: &mut TriggerBodyBuilder<'_>,
) -> Result<()> {
    let value = match value {
        Some(value) => value.checked(scope)?,
        None => turso_pg_parser::translator::PostgreSQLTranslator::new()
            .translate_function_body("SELECT ''::pg_catalog.void")
            .map_err(sql_parse_error)?,
    };
    builder.append_return_value(value)
}

/// Writes `statements`, a list of statements of a trigger body that read
/// `scope`, into `builder`.
fn write_statements(
    statements: &[Statement],
    scope: &BodyScope<'_>,
    builder: &mut TriggerBodyBuilder<'_>,
) -> Result<()> {
    builder.set_names(&scope.names);
    for statement in statements {
        match statement {
            Statement::Assign(assignment) => write_assignment(assignment, scope, builder)?,
            Statement::AssignVariable(assignment) => {
                let (variable, read) = scope.variable(assignment.dno);
                let value = assignment.value.checked(scope)?;
                builder.append_variable_assignment(variable, value)?;
                if assignment.not_null {
                    append_not_null_check(&assignment.name, read.clone(), builder)?;
                }
            }
            Statement::Return(row) => write_return(*row, scope.trigger().values.trigger, builder)?,
            Statement::ReturnValue(value) => write_return_value(value.as_ref(), scope, builder)?,
            Statement::If(stmt) => {
                // The conditions of all branches are checked first, because
                // the builder computes them only after this check.
                let conditions = stmt
                    .branches
                    .iter()
                    .map(|(condition, _)| condition.checked(scope))
                    .collect::<Result<Vec<_>>>()?;
                builder.append_if(
                    conditions
                        .into_iter()
                        .zip(&stmt.branches)
                        .map(|(condition, (_, body))| {
                            let write = |builder: &mut TriggerBodyBuilder<'_>| {
                                write_statements(body, scope, builder)
                            };
                            (condition, write)
                        }),
                    |builder| write_statements(&stmt.otherwise, scope, builder),
                )?;
            }
            Statement::Case(case) => write_case(case, scope, builder)?,
            Statement::Raise(raise) => write_raise(raise, scope, builder)?,
            Statement::Block(block) => {
                write_block(block, scope, builder)?;
                builder.set_names(&scope.names);
            }
            Statement::Query(query) => write_query(query, scope, builder)?,
            Statement::NoDestination => builder.append_error(BodyError {
                code: ERRCODE_SYNTAX_ERROR,
                texts: vec![
                    (
                        ErrorField::Message,
                        vec![TextPart::Fixed(
                            "query has no destination for result data".to_string(),
                        )],
                    ),
                    (
                        ErrorField::Hint,
                        vec![TextPart::Fixed(
                            "If you want to discard the results of a SELECT, use PERFORM instead."
                                .to_string(),
                        )],
                    ),
                ],
            })?,
            Statement::CaseNotFound => builder.append_error(BodyError {
                code: ERRCODE_CASE_NOT_FOUND,
                texts: vec![
                    (
                        ErrorField::Message,
                        vec![TextPart::Fixed("case not found".to_string())],
                    ),
                    (
                        ErrorField::Hint,
                        vec![TextPart::Fixed(
                            "CASE statement is missing ELSE part.".to_string(),
                        )],
                    ),
                ],
            })?,
        }
    }
    Ok(())
}

/// Writes `block`, a block of a trigger body in `scope`, into `builder`.
/// When the block starts, PostgreSQL gives each variable its default, in
/// the order of the declarations, so a default reads the variables before
/// it. The body has no loop, so it runs a block at most one time, and a
/// variable without a default is NULL when its block starts.
fn write_block(
    block: &Block,
    scope: &BodyScope<'_>,
    builder: &mut TriggerBodyBuilder<'_>,
) -> Result<()> {
    let mut scope = scope.clone();
    for variable in &block.variables {
        let default = match &variable.default {
            Some(default) => Some(default.checked(&scope)?),
            None => None,
        };
        let ty = match &variable.ty {
            VariableType::Named(name) => variable_type(name, builder)?,
            VariableType::OfVariable(dno) => {
                let (_, read) = scope.variable(*dno);
                builder
                    .value_type(read.clone())?
                    .expect("the PostgreSQL frontend types each value")
            }
            VariableType::OfColumn { table, column } => column_type(table, column, builder)?,
        };
        let body_variable = builder.declare_variable(&variable.name, ty);
        if let Some(default) = default {
            builder.append_variable_assignment(body_variable, default)?;
        }
        let read = builder.variable(body_variable);
        if variable.not_null {
            append_not_null_check(&variable.name, read.clone(), builder)?;
        }
        // The names of an outer block with the same label are hidden too.
        for names in [
            vec![variable.name.clone()],
            vec![block.label.clone(), variable.name.clone()],
        ] {
            scope.names.push((names, read.clone()));
        }
        builder.set_names(&scope.names);
        scope.variables.push((variable.dno, body_variable, read));
    }
    write_statements(&block.body, &scope, builder)
}

/// Writes `query`, an SQL statement of a body in `scope`, into `builder`. As
/// PostgreSQL does, INTO takes the first row, or NULL for each target when
/// there is no row, and FOUND says whether the statement gave or changed a
/// row.
fn write_query(
    query: &Query,
    scope: &BodyScope<'_>,
    builder: &mut TriggerBodyBuilder<'_>,
) -> Result<()> {
    query.reads.checked(scope)?;
    let changes_rows = !matches!(query.statement, ast::Stmt::Select(_));
    // A second row of RETURNING is an error, also without STRICT.
    let refuses_second_row = query.into.is_some() && (query.strict || changes_rows);
    let stop = match query.into {
        Some(_) if !changes_rows && refuses_second_row => Some(StopAfter::TwoRows),
        Some(_) if !changes_rows => Some(StopAfter::OneRow),
        _ => None,
    };
    let row = builder.append_query(Box::new(query.statement.clone()), stop)?;
    let fail = |code, message: &str, builder: &mut TriggerBodyBuilder<'_>| {
        builder.append_error(BodyError {
            code,
            texts: vec![(
                ErrorField::Message,
                vec![TextPart::Fixed(message.to_string())],
            )],
        })
    };
    if refuses_second_row {
        builder.append_if_rows(
            &row,
            RowTest::HasSecondRow,
            |builder| {
                fail(
                    ERRCODE_TOO_MANY_ROWS,
                    "query returned more than one row",
                    builder,
                )
            },
            |_| Ok(()),
        )?;
    }
    if query.strict {
        builder.append_if_rows(
            &row,
            RowTest::HasRow,
            |_| Ok(()),
            |builder| fail(ERRCODE_NO_DATA_FOUND, "query returned no rows", builder),
        )?;
    }
    for (position, target) in query.into.iter().flatten().enumerate() {
        // A target without a column is NULL.
        let value = match row.values.get(position) {
            Some(value) => value.clone(),
            None => ast::Expr::Literal(ast::Literal::Null),
        };
        match target {
            IntoTarget::Variable {
                dno,
                name,
                not_null,
            } => {
                let (variable, read) = scope.variable(*dno);
                let read = read.clone();
                builder.append_variable_assignment(variable, value)?;
                if *not_null {
                    append_not_null_check(name, read, builder)?;
                }
            }
            IntoTarget::New { column } => {
                write_new_row_assignment(column, value, scope, builder)?;
            }
        }
    }
    let Some(found) = scope.found else {
        return Ok(());
    };
    let (yes, no) = (boolean(true)?, boolean(false)?);
    builder.append_if_rows(
        &row,
        RowTest::HasRow,
        |builder| builder.append_variable_assignment(found, yes),
        |builder| builder.append_variable_assignment(found, no),
    )
}

/// The type `type_name`, a type of pg_catalog, as the typer of `builder`
/// types a value.
fn variable_type(type_name: &str, builder: &mut TriggerBodyBuilder<'_>) -> Result<ast::ValueType> {
    // The name is in quotes, because a name such as char reads as another
    // type without them.
    let null = turso_pg_parser::translator::PostgreSQLTranslator::new()
        .translate_function_body(&format!("SELECT NULL::pg_catalog.\"{type_name}\""))
        .map_err(sql_parse_error)?;
    Ok(builder
        .value_type(null)?
        .expect("the PostgreSQL frontend types each value"))
}

/// The type of the column `column` of the table `table`, whose name can have
/// a schema, as the typer of `builder` types a value. The body finds the
/// table as a statement does, so a table without a schema is found by the
/// search path.
fn column_type(
    table: &[String],
    column: &str,
    builder: &mut TriggerBodyBuilder<'_>,
) -> Result<ast::ValueType> {
    let quote = |name: &str| format!("\"{}\"", name.replace('"', "\"\""));
    let table = table
        .iter()
        .map(|name| quote(name))
        .collect::<Vec<_>>()
        .join(".");
    let query = turso_pg_parser::translator::PostgreSQLTranslator::new()
        .translate_function_body(&format!("SELECT (SELECT {} FROM {table})", quote(column)))
        .map_err(sql_parse_error)?;
    Ok(builder
        .value_type(query)?
        .expect("the PostgreSQL frontend types each value"))
}

/// Appends to `builder` the check that the variable `name`, which `read`
/// reads, is not NULL, as PostgreSQL checks a variable that is declared NOT
/// NULL.
fn append_not_null_check(
    name: &str,
    read: ast::Expr,
    builder: &mut TriggerBodyBuilder<'_>,
) -> Result<()> {
    let message = format!("null value cannot be assigned to variable \"{name}\" declared NOT NULL");
    let fail = |builder: &mut TriggerBodyBuilder<'_>| {
        builder.append_error(BodyError {
            code: ERRCODE_NULL_VALUE_NOT_ALLOWED,
            texts: vec![(ErrorField::Message, vec![TextPart::Fixed(message)])],
        })
    };
    builder.append_if([(ast::Expr::IsNull(Box::new(read)), fail)], |_| Ok(()))
}
/// Writes `case`, a CASE statement of a trigger body in `scope`, into
/// `builder`. As PostgreSQL does, the body computes the selector one time,
/// into a variable of the type of its value, and tests each WHEN part as
/// `variable IN (values)`.
fn write_case(
    case: &Case,
    scope: &BodyScope<'_>,
    builder: &mut TriggerBodyBuilder<'_>,
) -> Result<()> {
    let checked = |expression: &Expression| expression.checked(scope);
    // The builder computes the conditions only after these checks, so the
    // expressions of all WHEN parts are checked first.
    let selector = checked(&case.selector)?;
    let branches = case
        .branches
        .iter()
        .map(|(when_values, body)| {
            let when_values = match when_values {
                WhenValues::List(list) => {
                    WhenValues::List(list.iter().map(checked).collect::<Result<Vec<_>>>()?)
                }
                WhenValues::Query(query) => WhenValues::Query(Box::new(checked(query)?)),
            };
            Ok((when_values, body))
        })
        .collect::<Result<Vec<_>>>()?;
    let ty = builder
        .value_type(selector.clone())?
        .expect("the PostgreSQL frontend types each value");
    let variable = builder.declare_variable(&case.variable, ty);
    builder.append_variable_assignment(variable, selector)?;
    let branches = branches
        .into_iter()
        .map(|(when_values, body)| {
            let lhs = Box::new(builder.variable(variable));
            let condition = match when_values {
                WhenValues::List(list) => ast::Expr::InList {
                    lhs,
                    not: false,
                    rhs: list.into_iter().map(Box::new).collect(),
                },
                WhenValues::Query(query) => {
                    let ast::Expr::Subquery(query) = *query else {
                        unreachable!("the values of a WHEN part are a subquery, not {query}")
                    };
                    ast::Expr::InSelect {
                        lhs,
                        not: false,
                        rhs: query,
                    }
                }
            };
            (condition, body)
        })
        .collect::<Vec<_>>();
    builder.append_if(
        branches.into_iter().map(|(condition, body)| {
            let write =
                |builder: &mut TriggerBodyBuilder<'_>| write_statements(body, scope, builder);
            (condition, write)
        }),
        |builder| write_statements(&case.otherwise, scope, builder),
    )
}

/// Writes a RETURN of `row` into `builder`, the body of `trigger`. The row
/// decides what the statement does with the row of the trigger, as in
/// PostgreSQL.
fn write_return(
    row: ReturnedRow,
    trigger: &Trigger,
    builder: &mut TriggerBodyBuilder<'_>,
) -> Result<()> {
    match (&trigger.event, row) {
        (TriggerEvent::UpdateOf(_), _) => unreachable!("tursopg refuses UPDATE OF in a trigger"),
        // The statement writes or deletes the row.
        (TriggerEvent::Insert | TriggerEvent::Update, ReturnedRow::New)
        | (TriggerEvent::Delete, ReturnedRow::Old) => builder.append_return(),
        (TriggerEvent::Update, ReturnedRow::Old) => {
            keep_old_row(trigger, builder)?;
            builder.append_return();
        }
        // The statement does not write or delete the row, and the later
        // triggers of the row do not run, as when a BEFORE trigger of
        // PostgreSQL returns NULL.
        // FIXME(pg-ri-triggers): When the statement is the action of a
        // foreign key, PostgreSQL does not check the key after the action,
        // and keeps the child row without its parent. Core checks the key
        // then, and the statement fails with 23503. Actions that run as
        // triggers, as RI_FKey_cascade_del does, replace this.
        (TriggerEvent::Insert, ReturnedRow::Old)
        | (TriggerEvent::Delete, ReturnedRow::New)
        | (_, ReturnedRow::Null) => builder.append_skip_row(),
    }
    Ok(())
}

/// Writes `assignment`, an assignment to NEW of a trigger body in `scope`,
/// into `builder`.
fn write_assignment(
    assignment: &Assignment,
    scope: &BodyScope<'_>,
    builder: &mut TriggerBodyBuilder<'_>,
) -> Result<()> {
    let value = assignment.value.checked(scope);
    write_new_row_assignment_of(&assignment.column, value, scope, builder)
}

/// Writes an assignment of `value` to the field `column` of NEW into
/// `builder`, a body in `scope`.
fn write_new_row_assignment(
    column: &str,
    value: ast::Expr,
    scope: &BodyScope<'_>,
    builder: &mut TriggerBodyBuilder<'_>,
) -> Result<()> {
    write_new_row_assignment_of(column, Ok(value), scope, builder)
}

/// [write_new_row_assignment] of a value whose check can have failed. An
/// error of the target comes before the error of the value.
fn write_new_row_assignment_of(
    column: &str,
    value: Result<ast::Expr>,
    scope: &BodyScope<'_>,
    builder: &mut TriggerBodyBuilder<'_>,
) -> Result<()> {
    let TriggerScope { values, table, .. } = scope.trigger();
    let trigger = values.trigger;
    // PostgreSQL reads the target before the value.
    let column = field_of(table, Row::New, column)?;
    let value = value?;
    // In PostgreSQL, NEW is a NULL row in a DELETE trigger, and an
    // assignment to a field makes it a row that is not NULL. The body of a
    // DELETE trigger in core has no NEW row.
    if trigger.event == TriggerEvent::Delete {
        return Err(not_supported(format!(
            "an assignment to NEW in BEFORE DELETE trigger \"{}\"",
            trigger.name
        )));
    }
    // FIXME(pg-rowid): A trigger cannot set the rowid alias column, which an
    // integer primary key is in tursopg. A way for the body to set the rowid
    // of the row replaces this refusal.
    if column.is_rowid_alias() {
        return Err(not_supported(format!(
            "an assignment to the integer primary key NEW.{} in trigger \"{}\"",
            column.name, trigger.name
        )));
    }
    builder.append_new_row_assignment(&ast::Name::exact(column.name.clone()), value)
}

/// Writes `raise`, a RAISE statement of a trigger body in `scope`, into
/// `builder`. A parameter of the format that is NULL writes `<NULL>`, and an
/// option of USING that is NULL fails with 22004, as in PostgreSQL.
fn write_raise(
    raise: &Raise,
    scope: &BodyScope<'_>,
    builder: &mut TriggerBodyBuilder<'_>,
) -> Result<()> {
    let mut texts = Vec::with_capacity(raise.texts.len());
    for (field, parts) in &raise.texts {
        let mut text = Vec::with_capacity(parts.len());
        for part in parts {
            text.push(match part {
                RaisePart::Text(fixed) => TextPart::Fixed(fixed.clone()),
                RaisePart::Parameter(parameter) => {
                    let value = parameter.checked(scope)?;
                    TextPart::Value(value, IfNull::Text("<NULL>"))
                }
                RaisePart::Option(option) => {
                    let value = option.checked(scope)?;
                    let fail = IfNull::Fail {
                        code: ERRCODE_NULL_VALUE_NOT_ALLOWED,
                        message: "RAISE statement option cannot be null",
                    };
                    TextPart::Value(value, fail)
                }
            });
        }
        texts.push((*field, text));
    }
    builder.append_error(BodyError {
        code: ERRCODE_RAISE_EXCEPTION,
        texts,
    })
}

/// The column of `table` that the field `field` of `row` is. Fails with the
/// error of PostgreSQL for a field that the row does not have.
fn field_of<'a>(table: &'a BTreeTable, row: Row, field: &str) -> Result<&'a Column> {
    let (_, column) = table
        .get_column(field)
        .ok_or_else(|| no_field(row, field))?;
    Ok(column)
}

/// The error of PostgreSQL for a field `field` that `row` does not have.
fn no_field(row: Row, field: &str) -> LimboError {
    sqlstate_error(
        ERRCODE_UNDEFINED_COLUMN,
        format!("record \"{}\" has no field \"{field}\"", row.name()),
        None,
    )
}

/// Makes the UPDATE write the OLD row, and count it, as when a BEFORE UPDATE
/// trigger of PostgreSQL returns OLD: the body sets each column of NEW to its
/// value in OLD. A later trigger reads these values in NEW. The body leaves
/// out a generated column, which the statement computes after the BEFORE
/// triggers.
fn keep_old_row(trigger: &Trigger, builder: &mut TriggerBodyBuilder<'_>) -> Result<()> {
    let table = builder.table();
    // FIXME(pg-rowid): A trigger cannot set the rowid alias column, which an
    // integer primary key is in tursopg. So when the UPDATE changes the key,
    // the row cannot keep its old key, and gets the new key with the old
    // values of the other columns. A way for the body to keep the row at its
    // old key, or knowledge of whether the statement sets the key, replaces
    // this refusal.
    if table.get_rowid_alias_column().is_some() {
        return Err(not_supported(format!(
            "RETURN OLD in BEFORE UPDATE trigger \"{}\" on a table with an integer primary key",
            trigger.name
        )));
    }
    for column in table
        .columns()
        .iter()
        .filter(|column| !column.is_generated())
    {
        let name = ast::Name::exact(column.name.clone());
        let old = ast::Expr::Qualified(ast::Name::exact_str("old"), name.clone());
        builder.append_new_row_assignment(&name, old)?;
    }
    Ok(())
}

/// Compiles the trigger function whose tree of the PL/pgSQL compiler is
/// `function`. Refuses a function whose body tursopg cannot run. The parser
/// checks the parts of the CREATE FUNCTION statement around the body.
pub(crate) fn compile_trigger_function(
    name: &str,
    function: &PLpgSqlFunction,
) -> Result<TriggerFunction> {
    let block = function
        .action
        .as_ref()
        .ok_or_else(|| LimboError::InternalError("a PL/pgSQL function without a body".into()))?;
    let scope = Scope {
        function,
        name,
        called: None,
        blocks: Vec::new(),
    };
    let body = compile_block(&scope, block)?;
    Ok(TriggerFunction {
        name: name.to_string(),
        body: vec![Statement::Block(body)],
        assigned_trigger_variables: assigned_trigger_variables(function, block)?,
        found: found_of(function, block)?,
    })
}

/// The number of the datum of FOUND when `block`, the body of `function`, can
/// read it: when an expression or a statement has the word.
fn found_of(function: &PLpgSqlFunction, block: &PLpgSqlStmtBlock) -> Result<Option<i32>> {
    let mut reads = false;
    for_each_text(block, &mut |text| {
        reads |= text.to_ascii_lowercase().contains("found");
    })?;
    // The compiler gives only the number of the variable for `RETURN FOUND`.
    let tree = serde_json::to_value(block).map_err(|error| {
        LimboError::InternalError(format!("a PL/pgSQL block does not serialize: {error}"))
    })?;
    for_each_field(&tree, &mut |name, field| {
        reads |= name == "retvarno" && field.as_i64() == Some(i64::from(function.found_varno));
    });
    Ok(reads.then_some(function.found_varno))
}

/// Calls `visit` with the text of each expression and statement of `block`.
fn for_each_text(block: &PLpgSqlStmtBlock, visit: &mut impl FnMut(&str)) -> Result<()> {
    let tree = serde_json::to_value(block).map_err(|error| {
        LimboError::InternalError(format!("a PL/pgSQL block does not serialize: {error}"))
    })?;
    for_each_field(&tree, &mut |name, field| {
        if let ("query", Some(text)) = (name, field.as_str()) {
            visit(text);
        }
    });
    Ok(())
}

/// Compiles the function `name` that a statement calls, whose tree of the
/// PL/pgSQL compiler is `function`. Refuses a function whose body tursopg
/// cannot run.
pub(crate) fn compile_called_function(
    name: &str,
    function: &PLpgSqlFunction,
    parameters: &[SqlFunctionParameter],
    returns_void: bool,
    volatility: FunctionVolatility,
) -> Result<CalledFunction> {
    let block = function
        .action
        .as_ref()
        .ok_or_else(|| LimboError::InternalError("a PL/pgSQL function without a body".into()))?;
    assert_eq!(
        function.fn_argvarnos.len(),
        parameters.len(),
        "the PL/pgSQL compiler makes a variable for each parameter"
    );
    let scope = Scope {
        function,
        name,
        called: Some(CalledScope {
            parameters,
            returns_void,
        }),
        blocks: Vec::new(),
    };
    let body = compile_block(&scope, block)?;
    Ok(CalledFunction {
        name: name.to_string(),
        body: vec![Statement::Block(body)],
        parameters: function.fn_argvarnos.clone(),
        names: parameters
            .iter()
            .enumerate()
            .flat_map(|(position, parameter)| {
                let named = parameter.name.iter().flat_map(|parameter| {
                    [
                        vec![parameter.clone()],
                        vec![name.to_string(), parameter.clone()],
                    ]
                });
                named
                    .chain([vec![format!("${}", position + 1)]])
                    .map(move |names| (names, position))
            })
            .collect(),
        returns_void,
        volatility,
        found: found_of(function, block)?,
    })
}

/// The TG_ variables that the statements of `block`, the body of `function`,
/// assign.
fn assigned_trigger_variables(
    function: &PLpgSqlFunction,
    block: &PLpgSqlStmtBlock,
) -> Result<Vec<AssignedTriggerVariable>> {
    // An assignment can be in a statement of any kind, so the walk reads the
    // tree as JSON.
    let tree = serde_json::to_value(block).map_err(|error| {
        LimboError::InternalError(format!("a PL/pgSQL block does not serialize: {error}"))
    })?;
    let mut targets = Vec::new();
    for_each_field(&tree, &mut |name, field| {
        if name == "StmtAssign" {
            targets.extend(field["varno"].as_i64());
        }
    });
    // A query reads a TG_ variable by its name, as it reads each variable, so
    // the body keeps the variable.
    let mut texts = Vec::new();
    for_each_text(block, &mut |text| texts.push(text.to_ascii_lowercase()))?;
    let is_query = |text: &&String| {
        ["select", "insert", "update", "delete", "from"]
            .iter()
            .any(|word| text.contains(word))
    };
    for datum in &function.datums {
        if let Some(Datum::Var(variable)) = &datum.node {
            if texts
                .iter()
                .filter(is_query)
                .any(|text| text.contains(&variable.refname))
            {
                targets.push(i64::from(variable.dno));
            }
        }
    }
    let mut variables: Vec<AssignedTriggerVariable> = Vec::new();
    for dno in targets {
        let Ok(dno) = i32::try_from(dno) else {
            continue;
        };
        let variable = usize::try_from(dno)
            .ok()
            .and_then(|dno| function.datums.get(dno))
            .and_then(|datum| match datum.node.as_ref()? {
                Datum::Var(variable) => Some(variable),
                _ => None,
            });
        let Some(variable) = variable else {
            continue;
        };
        if variable.promise() == PLpgSqlPromiseType::PlpgsqlPromiseNone
            || variables.iter().any(|assigned| assigned.dno == dno)
        {
            continue;
        }
        let type_name = variable
            .datatype
            .as_ref()
            .map(|datatype| datatype.typname.clone())
            .ok_or_else(|| LimboError::InternalError("a TG_ variable without a type".into()))?;
        variables.push(AssignedTriggerVariable {
            dno,
            name: variable.refname.clone(),
            type_name,
            promise: variable.promise(),
        });
    }
    Ok(variables)
}

/// The variables that an expression of a trigger function can read at a
/// place of the body, as PL/pgSQL finds them by name: the variables that the
/// blocks around the place declare before it, from the innermost block, and
/// then the variables of the function, such as NEW and TG_OP.
#[derive(Clone)]
struct Scope<'a> {
    function: &'a PLpgSqlFunction,
    /// The name of the function. It is the label of the block that has the
    /// parameters, FOUND and the TG_ variables.
    name: &'a str,
    /// None for a trigger function.
    called: Option<CalledScope<'a>>,
    /// The blocks around the place, from the outermost: the label of each
    /// block, and the numbers of the datums of the variables that it
    /// declares before the place.
    blocks: Vec<(&'a str, Vec<i32>)>,
}

/// What a function that a statement calls has around its outermost block.
/// PL/pgSQL finds the parameters there, also with the name of the function as
/// the label.
#[derive(Clone, Copy)]
struct CalledScope<'a> {
    parameters: &'a [SqlFunctionParameter],
    returns_void: bool,
}

impl<'a> Scope<'a> {
    /// The datum of the parameter that `find` accepts, given its position from
    /// 0 and its name.
    fn parameter(&self, find: impl Fn(usize, Option<&str>) -> bool) -> Option<VariableRead> {
        let called = self.called.as_ref()?;
        let position = called
            .parameters
            .iter()
            .enumerate()
            .position(|(position, parameter)| find(position, parameter.name.as_deref()))?;
        Some(VariableRead::Declared(self.function.fn_argvarnos[position]))
    }

    /// The variable with the datum `dno`, None for a datum of another kind.
    fn variable(&self, dno: i32) -> Option<&'a PLpgSqlVar> {
        let datum = usize::try_from(dno)
            .ok()
            .and_then(|dno| self.function.datums.get(dno))?;
        match datum.node.as_ref()? {
            Datum::Var(variable) => Some(variable),
            _ => None,
        }
    }

    /// The name of the variable with the datum `dno`. The PL/pgSQL compiler
    /// makes a record for a parameter of a type that is not built in.
    fn datum_name(&self, dno: i32) -> &'a str {
        let datum = usize::try_from(dno)
            .ok()
            .and_then(|dno| self.function.datums.get(dno))
            .and_then(|datum| datum.node.as_ref());
        match datum {
            Some(Datum::Var(variable)) => &variable.refname,
            Some(Datum::Rec(record)) => &record.refname,
            _ => unreachable!("a variable has a name"),
        }
    }

    /// What the name `names` of an expression reads, when it reads a
    /// variable: `x` reads the variable x of the innermost block that
    /// declares one, else the TG_ variable x, and `b.x` reads the variable x
    /// of the block with the label b.
    fn read(&self, names: &[String]) -> Option<VariableRead> {
        match names {
            [name] => {
                if let Some(dno) = self.declared(self.blocks.iter().rev(), name) {
                    return Some(VariableRead::Declared(dno));
                }
                self.read_of_function(name)
            }
            [label, name] => {
                let labeled = self.blocks.iter().rev().filter(|(block, _)| block == label);
                self.declared(labeled, name)
                    .map(VariableRead::Declared)
                    .or_else(|| {
                        (self.name == label)
                            .then(|| self.read_of_function(name))
                            .flatten()
                    })
            }
            _ => None,
        }
    }

    /// What `name` reads outside all blocks: a parameter, FOUND or a TG_
    /// variable.
    fn read_of_function(&self, name: &str) -> Option<VariableRead> {
        // `$n` cannot be the name of a column, only of a parameter.
        if let Some(number) = name.strip_prefix('$') {
            let number: usize = number.parse().ok()?;
            return self.parameter(|position, _| position + 1 == number);
        }
        if self.called.is_some() {
            if let Some(read) = self.parameter(|_, parameter| parameter == Some(name)) {
                return Some(read);
            }
        }
        if name == "found" {
            return Some(VariableRead::Declared(self.function.found_varno));
        }
        self.function
            .datums
            .iter()
            .find_map(|datum| match datum.node.as_ref()? {
                Datum::Var(variable)
                    if variable.refname == *name
                        && variable.promise() != PLpgSqlPromiseType::PlpgsqlPromiseNone =>
                {
                    Some(VariableRead::Trigger(variable.dno, variable.promise()))
                }
                _ => None,
            })
    }

    /// The datum of the variable named `name` that the first of `blocks`, a
    /// list of blocks of the scope, declares.
    fn declared<'b>(
        &self,
        mut blocks: impl Iterator<Item = &'b (&'a str, Vec<i32>)>,
        name: &str,
    ) -> Option<i32>
    where
        'a: 'b,
    {
        blocks.find_map(|(_, variables)| {
            variables.iter().rev().copied().find(|dno| {
                self.variable(*dno)
                    .is_some_and(|variable| variable.refname == name)
            })
        })
    }
}

/// Compiles `block`, a block of a trigger function in `scope`: the
/// declarations of its variables, and its statements.
fn compile_block(scope: &Scope<'_>, block: &PLpgSqlStmtBlock) -> Result<Block> {
    if block.exceptions.is_some() {
        return Err(not_supported("an EXCEPTION section in a PL/pgSQL function"));
    }
    let mut scope = scope.clone();
    scope.blocks.push((&block.label, Vec::new()));
    let mut variables = Vec::with_capacity(block.initvarnos.len());
    for dno in &block.initvarnos {
        // The default of a variable reads the variables before it.
        variables.push(compile_variable(&scope, *dno)?);
        let (_, declared) = scope.blocks.last_mut().expect("the block is in the scope");
        declared.push(*dno);
    }
    let body = compile_statements(&scope, &block.body)?;
    Ok(Block {
        label: block.label.clone(),
        variables,
        body,
    })
}

/// Compiles the declaration of the variable with the datum `dno` in
/// `scope`. Refuses a variable of a type that the PL/pgSQL compiler of
/// libpg_query does not know, such as a type of a table or a domain, which
/// it gives as a record, a variable of a %TYPE type, a cursor, and a
/// variable named new or old.
fn compile_variable(scope: &Scope<'_>, dno: i32) -> Result<Variable> {
    let not_supported = |what: &str| not_supported(format!("{what} in a PL/pgSQL function"));
    let Some(variable) = scope.variable(dno) else {
        return Err(not_supported(
            "a variable of a row type or of a type that is not built in",
        ));
    };
    // `new.a` and RETURN NEW still read the row NEW when a variable is named
    // new, and only `new` alone reads the variable.
    if scope.called.is_none() && is_row_qualifier(&variable.refname) {
        return Err(not_supported(&format!(
            "a variable named {}",
            variable.refname
        )));
    }
    let datatype = variable
        .datatype
        .as_ref()
        .ok_or_else(|| LimboError::InternalError("a PL/pgSQL variable without a type".into()))?;
    let ty = if datatype.typoid == 0 {
        // The compiler gives a %TYPE type, such as `t.a%TYPE`, only as the
        // text that the function writes.
        type_of(scope, &datatype.typname).ok_or_else(|| {
            not_supported(&format!(
                "the type {}, which is not a variable or a column with %TYPE,",
                datatype.typname
            ))
        })?
    } else {
        VariableType::Named(datatype.typname.clone())
    };
    if variable.cursor_explicit_expr.is_some() || datatype.typname == "refcursor" {
        return Err(not_supported("a cursor"));
    }
    let default = match &variable.default_val {
        Some(default) => Some(compile_value(scope, default, "the default of a variable")?),
        None => None,
    };
    Ok(Variable {
        dno,
        name: variable.refname.clone(),
        ty,
        default,
        not_null: variable.notnull,
    })
}

/// The type that `text`, a type written with %TYPE such as `x%TYPE` or
/// `t.c%TYPE`, names in `scope`. None for another text, such as a name in
/// quotes, which this function does not read.
fn type_of(scope: &Scope<'_>, text: &str) -> Option<VariableType> {
    let names = text
        .get(..text.len().checked_sub("%type".len())?)
        .filter(|_| text[text.len() - "%type".len()..].eq_ignore_ascii_case("%type"))?;
    let names: Vec<String> = names
        .split('.')
        .map(|name| {
            let simple =
                !name.is_empty() && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
            simple.then(|| name.to_ascii_lowercase())
        })
        .collect::<Option<_>>()?;
    match names.as_slice() {
        [_] => match scope.read(&names)? {
            VariableRead::Declared(dno) => Some(VariableType::OfVariable(dno)),
            VariableRead::Trigger(dno, _) => {
                let variable = scope.variable(dno)?;
                Some(VariableType::Named(
                    variable.datatype.as_ref()?.typname.clone(),
                ))
            }
        },
        [table @ .., column] if (1..=2).contains(&table.len()) => Some(VariableType::OfColumn {
            table: table.to_vec(),
            column: column.clone(),
        }),
        _ => None,
    }
}

/// Compiles `statements`, a list of statements in `scope`. Leaves out the
/// statements after a statement that ends the function, which do not run,
/// but refuses them as the statements that run.
fn compile_statements(scope: &Scope<'_>, statements: &[PLpgSqlStmt]) -> Result<Vec<Statement>> {
    let mut compiled: Vec<Statement> = Vec::with_capacity(statements.len());
    for statement in statements {
        let statement = compile_statement(scope, statement)?;
        if !ends(&compiled) {
            compiled.push(statement);
        }
    }
    Ok(compiled)
}

/// Compiles `statement`, a statement in `scope`.
fn compile_statement(scope: &Scope<'_>, statement: &PLpgSqlStmt) -> Result<Statement> {
    let not_supported = |what: &str| not_supported(format!("{what} in a PL/pgSQL function"));
    let statement = statement
        .node
        .as_ref()
        .ok_or_else(|| LimboError::InternalError("a PL/pgSQL statement without a kind".into()))?;
    Ok(match statement {
        StatementNode::StmtReturn(stmt) if scope.called.is_some() => {
            Statement::ReturnValue(compile_return_value(scope, stmt)?)
        }
        StatementNode::StmtReturn(stmt) => {
            let row = row_of_return(scope.function, stmt)?
                .ok_or_else(|| not_supported("a RETURN of a value other than NEW, OLD or NULL"))?;
            Statement::Return(row)
        }
        StatementNode::StmtAssign(stmt) => compile_assignment(scope, stmt)?,
        StatementNode::StmtBlock(stmt) => Statement::Block(compile_block(scope, stmt)?),
        StatementNode::StmtIf(stmt) => Statement::If(compile_if(scope, stmt)?),
        StatementNode::StmtCase(stmt) => compile_case(scope, stmt)?,
        StatementNode::StmtRaise(stmt) => Statement::Raise(compile_raise(scope, stmt)?),
        StatementNode::StmtExecsql(stmt) => compile_sql_statement(scope, stmt)?,
        StatementNode::StmtPerform(stmt) => {
            let (statement, reads) = compile_query(scope, stmt.expr.as_ref())?;
            Statement::Query(Query {
                statement,
                reads,
                into: None,
                strict: false,
            })
        }
        other => return Err(not_supported(statement_name(other))),
    })
}

/// Compiles the SQL statement `stmt` in `scope`, with the targets of its INTO.
fn compile_sql_statement(scope: &Scope<'_>, stmt: &PLpgSqlStmtExecsql) -> Result<Statement> {
    let not_supported = |what: &str| not_supported(format!("{what} in a PL/pgSQL function"));
    let (statement, reads) = compile_query(scope, stmt.sqlstmt.as_ref())?;
    let datum = |dno: i32| {
        usize::try_from(dno)
            .ok()
            .and_then(|dno| scope.function.datums.get(dno))
            .and_then(|datum| datum.node.as_ref())
    };
    if !stmt.into {
        if matches!(statement, ast::Stmt::Select(_)) {
            return Ok(Statement::NoDestination);
        }
        return Ok(Statement::Query(Query {
            statement,
            reads,
            into: None,
            strict: false,
        }));
    }
    let Some(Datum::Row(row)) = datum(stmt.target_dno) else {
        return Err(not_supported("INTO a variable of a row type"));
    };
    let into = row
        .fields
        .iter()
        .map(|field| match datum(field.varno) {
            Some(Datum::Var(variable))
                if variable.promise() == PLpgSqlPromiseType::PlpgsqlPromiseNone =>
            {
                Ok(IntoTarget::Variable {
                    dno: field.varno,
                    name: variable.refname.clone(),
                    not_null: variable.notnull,
                })
            }
            Some(Datum::Recfield(target)) if target.recparentno == scope.function.new_varno => {
                Ok(IntoTarget::New {
                    column: target.fieldname.clone(),
                })
            }
            _ => Err(not_supported(&format!("INTO {}", field.name))),
        })
        .collect::<Result<Vec<_>>>()?;
    Ok(Statement::Query(Query {
        statement,
        reads,
        into: Some(into),
        strict: stmt.strict,
    }))
}

/// Compiles `expr`, an SQL statement in `scope`. Gives the statement, and what
/// it reads. Refuses the statements that tursopg cannot run in a body.
fn compile_query(scope: &Scope<'_>, expr: Option<&PLpgSqlExpr>) -> Result<(ast::Stmt, Expression)> {
    let expr = expr.ok_or_else(|| {
        LimboError::InternalError("an SQL statement of a PL/pgSQL function without a text".into())
    })?;
    let Some((tree, statement)) =
        turso_pg_parser::plpgsql::statement(expr).map_err(sql_parse_error)?
    else {
        return Err(not_supported(
            "an SQL statement other than SELECT, INSERT, UPDATE and DELETE in a PL/pgSQL function",
        ));
    };
    // The checks of the names are the same as for a query in an expression.
    let reads = compile_expression(scope, &tree, ast::Expr::Literal(ast::Literal::Null))?;
    Ok((statement, reads.of_statement()))
}

/// Compiles the value of the RETURN `stmt` of a function that a statement
/// calls, in `scope`. None in a function that returns void.
fn compile_return_value(scope: &Scope<'_>, stmt: &PLpgSqlStmtReturn) -> Result<Option<Expression>> {
    if scope.called.is_some_and(|called| called.returns_void) {
        return Ok(None);
    }
    if let Some(expr) = &stmt.expr {
        return compile_value(scope, expr, "a RETURN").map(Some);
    }
    // The compiler gives only the number of the variable for `RETURN x`.
    let name = "a variable".to_string();
    let is_read = scope.function.fn_argvarnos.contains(&stmt.retvarno)
        || scope.function.found_varno == stmt.retvarno
        || scope
            .blocks
            .iter()
            .any(|(_, variables)| variables.contains(&stmt.retvarno));
    if !is_read {
        return Err(not_supported(
            "a RETURN of a variable that no block declares in a PL/pgSQL function",
        ));
    }
    Ok(Some(Expression::new(
        ast::Expr::Id(ast::Name::exact(name.clone())),
        Vec::new(),
        false,
        vec![(vec![name], VariableRead::Declared(stmt.retvarno))],
    )))
}

/// Compiles the assignment `stmt` in `scope`. Refuses an assignment that sets
/// something other than a variable of a block or a column of NEW, and an
/// assignment whose value tursopg cannot read (see [compile_expression]).
fn compile_assignment(scope: &Scope<'_>, stmt: &PLpgSqlStmtAssign) -> Result<Statement> {
    let not_supported = |what: &str| not_supported(format!("{what} in a PL/pgSQL function"));
    let expr = stmt
        .expr
        .as_ref()
        .ok_or_else(|| LimboError::InternalError("a PL/pgSQL assignment without a value".into()))?;
    let assignment = turso_pg_parser::plpgsql::assignment(expr).map_err(sql_parse_error)?;
    // The compiler gives the variable or the field that the assignment sets.
    // For a field whose name is a keyword, such as `NEW.by`, it gives the row,
    // and the name of the field comes first after it.
    let target = usize::try_from(stmt.varno)
        .ok()
        .and_then(|varno| scope.function.datums.get(varno))
        .and_then(|datum| datum.node.as_ref());
    let value = |assignment: turso_pg_parser::plpgsql::Assignment| {
        let Some((tree, value)) = assignment.value else {
            return Err(not_supported(
                "an assignment whose value is a query with FROM or another clause",
            ));
        };
        compile_expression(scope, &tree, value)
    };
    // The compiler finds the variable of the assignment as PL/pgSQL does, so
    // a variable of a block is in the scope.
    let declared = scope
        .blocks
        .iter()
        .any(|(_, variables)| variables.contains(&stmt.varno));
    let is_parameter = scope.function.fn_argvarnos.contains(&stmt.varno);
    if is_parameter && assignment.indirection.is_empty() {
        return Ok(Statement::AssignVariable(VariableAssignment {
            dno: stmt.varno,
            name: scope.datum_name(stmt.varno).to_string(),
            value: value(assignment)?,
            not_null: false,
        }));
    }
    if scope.called.is_some() && !declared {
        return Err(not_supported(
            "an assignment to a field, to an element of an array or to a variable that no block declares",
        ));
    }
    let is_trigger_variable = matches!(
        target,
        Some(Datum::Var(variable)) if variable.promise() != PLpgSqlPromiseType::PlpgsqlPromiseNone
    );
    if let (Some(Datum::Var(variable)), true) = (target, declared || is_trigger_variable) {
        if !assignment.indirection.is_empty() {
            return Err(not_supported("an assignment to an element of an array"));
        }
        return Ok(Statement::AssignVariable(VariableAssignment {
            dno: stmt.varno,
            name: variable.refname.clone(),
            value: value(assignment)?,
            not_null: variable.notnull,
        }));
    }
    let (row, column, rest) = match target {
        Some(Datum::Recfield(field)) => (
            field.recparentno,
            &field.fieldname,
            assignment.indirection.as_slice(),
        ),
        Some(Datum::Rec(row)) => match assignment.indirection.split_first() {
            Some((
                Tree {
                    node: Some(Node::String(name)),
                },
                rest,
            )) => (row.dno, &name.sval, rest),
            _ => {
                return Err(not_supported(&format!(
                    "an assignment to the whole row {}",
                    row.refname.to_uppercase()
                )))
            }
        },
        Some(Datum::Var(_) | Datum::Row(_)) => {
            return Err(not_supported("an assignment to a variable"))
        }
        None => {
            return Err(LimboError::InternalError(
                "an assignment to a variable that the function does not have".into(),
            ))
        }
    };
    if row != scope.function.new_varno {
        assert_eq!(
            row, scope.function.old_varno,
            "a trigger function has only the rows NEW and OLD, because tursopg refuses a \
             variable of a row type"
        );
        return Err(not_supported("an assignment to a field of OLD"));
    }
    match rest.first().and_then(|node| node.node.as_ref()) {
        None => {}
        Some(Node::AIndices(_)) => {
            return Err(not_supported("an assignment to an element of an array"))
        }
        Some(_) => return Err(not_supported("an assignment to a field of a field")),
    }
    // PostgreSQL refuses it with 0A000 when the assignment runs.
    if is_system_column(column) {
        return Err(not_supported(&format!(
            "an assignment to the system column {column}"
        )));
    }
    let column = column.clone();
    Ok(Statement::Assign(Assignment {
        column,
        value: value(assignment)?,
    }))
}

/// Compiles the IF statement `stmt` in `scope`, with its ELSIF and ELSE
/// parts.
fn compile_if(scope: &Scope<'_>, stmt: &PLpgSqlStmtIf) -> Result<If> {
    let condition = |expr: Option<&PLpgSqlExpr>| {
        let expr =
            expr.ok_or_else(|| LimboError::InternalError("an IF without a condition".into()))?;
        compile_value(scope, expr, "a condition")
    };
    let mut branches = Vec::with_capacity(1 + stmt.elsif_list.len());
    branches.push((
        condition(stmt.cond.as_ref())?,
        compile_statements(scope, &stmt.then_body)?,
    ));
    for elsif in &stmt.elsif_list {
        branches.push((
            condition(elsif.cond.as_ref())?,
            compile_statements(scope, &elsif.stmts)?,
        ));
    }
    Ok(If {
        branches,
        otherwise: compile_statements(scope, &stmt.else_body)?,
    })
}

/// Compiles the CASE statement `stmt` in `scope`, with its WHEN parts and
/// its ELSE part. A searched CASE is an IF whose ELSE part fails with 20000
/// when the CASE has no ELSE.
fn compile_case(scope: &Scope<'_>, stmt: &PLpgSqlStmtCase) -> Result<Statement> {
    fn expr_of(when: &PLpgSqlCaseWhen) -> Result<&PLpgSqlExpr> {
        when.expr
            .as_ref()
            .ok_or_else(|| LimboError::InternalError("a WHEN without an expression".into()))
    }
    let selector = stmt
        .t_expr
        .as_ref()
        .map(|selector| compile_value(scope, selector, "the selector of CASE"))
        .transpose()?;
    let mut conditions = Vec::new();
    let mut lists = Vec::new();
    for when in &stmt.case_when_list {
        let expr = expr_of(when)?;
        match selector {
            None => {
                let condition = compile_value(scope, expr, "a condition")?;
                conditions.push((condition, compile_statements(scope, &when.stmts)?));
            }
            Some(_) => {
                let when_values = compile_when_values(scope, expr)?;
                lists.push((when_values, compile_statements(scope, &when.stmts)?));
            }
        }
    }
    let otherwise = if stmt.have_else {
        compile_statements(scope, &stmt.else_stmts)?
    } else {
        vec![Statement::CaseNotFound]
    };
    let Some(selector) = selector else {
        return Ok(Statement::If(If {
            branches: conditions,
            otherwise,
        }));
    };
    let variable = usize::try_from(stmt.t_varno)
        .ok()
        .and_then(|varno| scope.function.datums.get(varno))
        .and_then(|datum| datum.node.as_ref());
    let Some(Datum::Var(variable)) = variable else {
        unreachable!("the PL/pgSQL compiler gives a simple CASE a variable for its selector")
    };
    Ok(Statement::Case(Case {
        variable: variable.refname.clone(),
        selector,
        branches: lists,
        otherwise,
    }))
}

/// Compiles the values of `expr`, the expression of a WHEN part of a simple
/// CASE in `scope`. The PL/pgSQL compiler writes the values `1, 2` as
/// `"__Case__Variable_N__" IN (1, 2)`, where the variable holds the selector,
/// and one query in parentheses as `"__Case__Variable_N__" IN (SELECT ...)`.
fn compile_when_values(scope: &Scope<'_>, expr: &PLpgSqlExpr) -> Result<WhenValues<Expression>> {
    let value = turso_pg_parser::plpgsql::value(expr).map_err(sql_parse_error)?;
    match value {
        Some((
            Tree {
                node: Some(Node::AExpr(test)),
            },
            ast::Expr::InList { rhs: values, .. },
        )) => {
            let Some(Node::List(trees)) = test.rexpr.and_then(|list| list.node) else {
                unreachable!("an IN list has a list of values")
            };
            let values = trees
                .items
                .iter()
                .zip(values)
                .map(|(tree, value)| compile_expression(scope, tree, *value))
                .collect::<Result<_>>()?;
            Ok(WhenValues::List(values))
        }
        Some((
            Tree {
                node: Some(Node::SubLink(mut link)),
            },
            ast::Expr::InSelect { rhs: query, .. },
        )) => {
            // The variable of the selector is not a part of the values.
            link.testexpr = None;
            let tree = Tree {
                node: Some(Node::SubLink(link)),
            };
            let query = compile_expression(scope, &tree, ast::Expr::Subquery(query))?;
            Ok(WhenValues::Query(Box::new(query)))
        }
        _ => unreachable!("the PL/pgSQL compiler writes the values of WHEN in an IN test"),
    }
}

/// The level of RAISE EXCEPTION: ERROR in elog.h of PostgreSQL.
const RAISE_EXCEPTION_LEVEL: i32 = 21;

/// Compiles the RAISE statement `stmt` in `scope`. Refuses the levels
/// other than EXCEPTION, the RAISE of a condition, the options of USING
/// other than MESSAGE, DETAIL and HINT, and an option that is given two
/// times. PostgreSQL refuses an option that is given two times when the
/// RAISE runs.
fn compile_raise(scope: &Scope<'_>, stmt: &PLpgSqlStmtRaise) -> Result<Raise> {
    let not_supported = |what: &str| not_supported(format!("{what} in a PL/pgSQL function"));
    // The server of tursopg cannot send the notice of a lower level.
    if stmt.elog_level != RAISE_EXCEPTION_LEVEL {
        return Err(not_supported(&format!(
            "RAISE {}",
            level_name(stmt.elog_level)
        )));
    }
    // A condition, as in `RAISE unique_violation` or `RAISE SQLSTATE
    // '22012'`, gives the code of the error. The code of an error of a
    // trigger body is a `&'static str` (BodyError::code), so it cannot be a
    // code from the text of the function.
    if !stmt.condname.is_empty() {
        return Err(not_supported("RAISE of a condition"));
    }
    let mut texts = Vec::with_capacity(1 + stmt.options.len());
    // libpg_query gives the same empty message for a RAISE without a format,
    // such as `RAISE EXCEPTION USING MESSAGE = 'm'`, and for the format ''.
    // The parser refuses the format '' before USING (see the FIXME of
    // refuse_empty_format_before_using), so an empty message here with
    // options is no format.
    if !stmt.message.is_empty() {
        texts.push((ErrorField::Message, message_parts(scope, stmt)?));
    }
    for option in &stmt.options {
        let option_type = option.opt_type();
        let name = option_type
            .as_str_name()
            .trim_start_matches("PLPGSQL_RAISEOPTION_");
        let field = match option_type {
            PLpgSqlRaiseOptionType::PlpgsqlRaiseoptionMessage => ErrorField::Message,
            PLpgSqlRaiseOptionType::PlpgsqlRaiseoptionDetail => ErrorField::Detail,
            PLpgSqlRaiseOptionType::PlpgsqlRaiseoptionHint => ErrorField::Hint,
            // ERRCODE gives the code of the error, which BodyError::code
            // cannot hold (see the condition above). The error of core has no
            // fields for the names that the other options give.
            _ => return Err(not_supported(&format!("RAISE with the option {name}"))),
        };
        if texts.iter().any(|(given, _)| *given == field) {
            return Err(not_supported(&format!(
                "a RAISE that gives {name} two times"
            )));
        }
        let expr = option.expr.as_ref().ok_or_else(|| {
            LimboError::InternalError("an option of RAISE without a value".into())
        })?;
        let value = compile_value(scope, expr, "an option of RAISE")?;
        texts.push((field, vec![RaisePart::Option(value)]));
    }
    if !texts.iter().any(|(field, _)| *field == ErrorField::Message) {
        // libpg_query gives the same tree for the format '' without USING,
        // which gives an empty message, and for a bare RAISE, which raises
        // again the error that an EXCEPTION section caught.
        if stmt.options.is_empty() {
            return Err(not_supported(
                "a RAISE without a message or with an empty message",
            ));
        }
        // Without a message, PostgreSQL gives the SQLSTATE as the message.
        // tursopg refuses the RAISE of a condition and ERRCODE, so the
        // SQLSTATE is P0001.
        let sqlstate = RaisePart::Text(ERRCODE_RAISE_EXCEPTION.to_string());
        texts.insert(0, (ErrorField::Message, vec![sqlstate]));
    }
    Ok(Raise { texts })
}

/// The name of `level`, a level of RAISE other than EXCEPTION.
fn level_name(level: i32) -> &'static str {
    // The levels of elog.h that the PL/pgSQL compiler gives a RAISE.
    match level {
        14 => "DEBUG",
        15 => "LOG",
        17 => "INFO",
        18 => "NOTICE",
        19 => "WARNING",
        _ => unreachable!("the PL/pgSQL compiler gives a RAISE no level {level}"),
    }
}

/// The parts of the message of the RAISE `stmt` in `scope`: the texts of
/// its format, with the next parameter in the place of each `%`, and one `%`
/// for each `%%`. The text of a parameter is not read as a format.
fn message_parts(scope: &Scope<'_>, stmt: &PLpgSqlStmtRaise) -> Result<Vec<RaisePart>> {
    let mut parameters = stmt.params.iter();
    let mut parts = Vec::with_capacity(2 * stmt.params.len() + 1);
    let mut text = String::new();
    let mut chars = stmt.message.chars().peekable();
    while let Some(c) = chars.next() {
        if c != '%' || chars.next_if_eq(&'%').is_some() {
            text.push(c);
            continue;
        }
        let parameter = parameters
            .next()
            .expect("the PL/pgSQL compiler checks that a RAISE has a parameter for each %");
        if !text.is_empty() {
            parts.push(RaisePart::Text(std::mem::take(&mut text)));
        }
        let parameter = compile_value(scope, parameter, "a parameter of RAISE")?;
        parts.push(RaisePart::Parameter(parameter));
    }
    assert!(
        parameters.next().is_none(),
        "the PL/pgSQL compiler checks that a RAISE has a % for each parameter"
    );
    if !text.is_empty() {
        parts.push(RaisePart::Text(text));
    }
    Ok(parts)
}

/// Compiles `expr`, an expression in `scope` that `what` names in an
/// error. Refuses an expression that is a query with FROM or another clause,
/// and an expression that tursopg cannot read (see [compile_expression]).
fn compile_value(scope: &Scope<'_>, expr: &PLpgSqlExpr, what: &str) -> Result<Expression> {
    let Some((tree, value)) = turso_pg_parser::plpgsql::value(expr).map_err(sql_parse_error)?
    else {
        return Err(not_supported(format!(
            "{what} that is a query with FROM or another clause in a PL/pgSQL function"
        )));
    };
    compile_expression(scope, &tree, value)
}

/// Compiles `expr`, an expression in `scope` whose parse tree is `tree`, with
/// the variables that it reads. Each expression of the body goes through
/// this function. Refuses an expression that reads a variable that `scope`
/// does not find, such as the whole row NEW or
/// OLD, a system column of NEW or OLD, or a parameter.
///
/// Also refuses a query in the expression that names a table or an alias
/// `new` or `old`, in any case. PostgreSQL fails with 42702 when such a query
/// reads `new.x`, because `new.x` can be a column of the table or a field of
/// NEW, and reads `"Old".x` as a column of the table "Old". The builder of
/// the body reads both as fields (see the FIXME(pg-triggers) of its
/// row_references).
fn compile_expression(scope: &Scope<'_>, tree: &Tree, expr: ast::Expr) -> Result<Expression> {
    let not_supported = |what: &str| not_supported(format!("{what} in a PL/pgSQL function"));
    // The parse tree has nodes of many kinds, and a column reference can be
    // in any of them, so the walk reads the tree as JSON.
    let tree = serde_json::to_value(tree).map_err(|error| {
        LimboError::InternalError(format!("a PL/pgSQL value does not serialize: {error}"))
    })?;
    let mut references = Vec::new();
    let mut names_a_row = false;
    let mut has_parameter = false;
    let mut sorts_by_output_name = false;
    let mut has_subquery = false;
    for_each_field(&tree, &mut |name, field| match name {
        "ColumnRef" => references.push((field["location"].as_i64(), column_names(field))),
        "ParamRef" if scope.called.is_some() => {
            references.push((field["location"].as_i64(), parameter_name(field)));
        }
        "ParamRef" => has_parameter = true,
        "SubLink" => has_subquery = true,
        // A table, a query or a function in FROM has the alias, else a table
        // has its name.
        "aliasname" => names_a_row |= is_row_name(field),
        "RangeVar" if field["alias"].is_null() => names_a_row |= is_row_name(&field["relname"]),
        "SelectStmt" => {
            sorts_by_output_name |= sorts_by_name_of_row_field(field);
        }
        _ => {}
    });
    // Only a trigger function has the rows NEW and OLD.
    let is_trigger = scope.called.is_none();
    if names_a_row && is_trigger {
        return Err(not_supported(
            "a query that names a table or an alias new or old",
        ));
    }
    if has_parameter {
        return Err(not_supported("a parameter"));
    }
    // FIXME(pg-triggers): PostgreSQL reads a name in ORDER BY and DISTINCT
    // ON as the name of a result column first, and a name in GROUP BY when
    // no column of the FROM tables has that name. The result column `NEW.a`
    // has the name a. Core reads NEW.a as a parameter, which gives the name
    // to no result column that these clauses read. Names of result columns
    // that these clauses read replace this refusal.
    if sorts_by_output_name {
        return Err(not_supported(
            "ORDER BY, GROUP BY or DISTINCT ON in a query whose result has a field of NEW or \
             OLD without an alias",
        ));
    }
    references.sort_by_key(|(location, _)| *location);
    let mut fields = Vec::new();
    let mut variables = Vec::new();
    for (_, names) in references {
        if let Some(read) = scope.read(&names) {
            variables.push((names, read));
            continue;
        }
        let row = match names.first().map(String::as_str) {
            Some("new") if is_trigger => Some(Row::New),
            Some("old") if is_trigger => Some(Row::Old),
            Some(name) if name.starts_with('$') => {
                return Err(sqlstate_error(
                    ERRCODE_UNDEFINED_PARAMETER,
                    format!("there is no parameter {name}"),
                    None,
                ))
            }
            _ => None,
        };
        match (row, names.as_slice()) {
            (Some(row), [_, field]) if field != "*" => {
                if is_system_column(field) {
                    return Err(not_supported(&format!(
                        "a read of the system column {field} of {}",
                        row.name().to_uppercase()
                    )));
                }
                fields.push(RowField {
                    row,
                    field: field.clone(),
                    has_datum: has_field_datum(scope.function, row, field),
                });
            }
            (Some(row), _) => {
                return Err(not_supported(&format!(
                    "a read of the whole row {}",
                    row.name().to_uppercase()
                )))
            }
            // FIXME(pg-triggers): core reads the qualifier new or old of a
            // column in any case as the row NEW or OLD (see the FIXME of
            // TriggerBodyBuilder::row_references). PostgreSQL reads only new
            // and old as these rows, so `"Old".a` reads a table "Old". A rule
            // of the dialect for these names replaces this refusal.
            (None, [qualifier, _] | [_, qualifier, _])
                if is_trigger && is_row_qualifier(qualifier) =>
            {
                return Err(not_supported(&format!(
                    "the qualifier \"{qualifier}\", which differs from new or old only in case,"
                )))
            }
            // Core finds what another name reads: a column of the query, or
            // nothing, as for a variable of a block that ends before the
            // expression.
            (None, _) => {}
        }
    }
    Ok(Expression::new(expr, fields, has_subquery, variables))
}

/// Whether the PL/pgSQL compiler made a datum for the field `field` of `row`
/// in `function` (see [RowField::has_datum]).
fn has_field_datum(function: &PLpgSqlFunction, row: Row, field: &str) -> bool {
    let row = match row {
        Row::New => function.new_varno,
        Row::Old => function.old_varno,
    };
    function.datums.iter().any(|datum| {
        matches!(
            datum.node.as_ref(),
            Some(Datum::Recfield(recfield)) if recfield.recparentno == row && recfield.fieldname == field
        )
    })
}

/// Whether `select`, a `SelectStmt` node as JSON, has a result column that is
/// a field of NEW or OLD without an alias, and ORDER BY, GROUP BY or DISTINCT
/// ON, which can read the name of that column.
fn sorts_by_name_of_row_field(select: &Value) -> bool {
    // A plain DISTINCT has one term without a node.
    let has_terms = |clause: &str| {
        select[clause]
            .as_array()
            .is_some_and(|terms| terms.iter().any(|term| !term["node"].is_null()))
    };
    let unaliased_row_field = select["target_list"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|target| &target["node"]["ResTarget"])
        .any(|target| {
            target["name"].as_str().is_none_or(str::is_empty)
                && is_row_name(
                    &target["val"]["node"]["ColumnRef"]["fields"][0]["node"]["String"]["sval"],
                )
        });
    unaliased_row_field
        && (has_terms("sort_clause") || has_terms("group_clause") || has_terms("distinct_clause"))
}

/// Calls `visit` with the name and the value of each field of each object in
/// `tree`, a parse tree as JSON.
fn for_each_field(tree: &Value, visit: &mut impl FnMut(&str, &Value)) {
    match tree {
        Value::Array(items) => items.iter().for_each(|item| for_each_field(item, visit)),
        Value::Object(fields) => {
            for (name, field) in fields {
                visit(name, field);
                for_each_field(field, visit);
            }
        }
        _ => {}
    }
}

/// The names of the column reference `column_ref`, a `ColumnRef` node as
/// JSON. A `*` is the name "*".
fn column_names(column_ref: &Value) -> Vec<String> {
    column_ref["fields"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|field| match field["node"]["String"]["sval"].as_str() {
            Some(name) => name.to_string(),
            None => "*".to_string(),
        })
        .collect()
}

/// The name of the parameter reference `param_ref`, a `ParamRef` node as JSON,
/// as PL/pgSQL names the parameter, such as `$1`.
fn parameter_name(param_ref: &Value) -> Vec<String> {
    vec![format!("${}", param_ref["number"])]
}

/// Whether core reads `name`, a name as JSON, as the name of the row NEW or
/// OLD (see [is_row_qualifier]).
fn is_row_name(name: &Value) -> bool {
    name.as_str().is_some_and(is_row_qualifier)
}

/// Whether core reads the qualifier `name` as the row NEW or OLD: new or old
/// in any case of its ASCII letters.
fn is_row_qualifier(name: &str) -> bool {
    name.eq_ignore_ascii_case("new") || name.eq_ignore_ascii_case("old")
}

/// The row that `stmt` returns, None for a RETURN of another value. The
/// compiler gives the number of the variable for a RETURN of a row variable,
/// and the text of the expression for a RETURN of any other value.
fn row_of_return(
    function: &PLpgSqlFunction,
    stmt: &PLpgSqlStmtReturn,
) -> Result<Option<ReturnedRow>> {
    Ok(match &stmt.expr {
        None if stmt.retvarno == function.new_varno => Some(ReturnedRow::New),
        None if stmt.retvarno == function.old_varno => Some(ReturnedRow::Old),
        None => None,
        Some(expr) => is_null(expr)?.then_some(ReturnedRow::Null),
    })
}

/// Whether the expression `expr` of a PL/pgSQL statement is the constant
/// NULL.
fn is_null(expr: &PLpgSqlExpr) -> Result<bool> {
    let value = turso_pg_parser::plpgsql::selected_value(expr).map_err(sql_parse_error)?;
    Ok(matches!(
        value.and_then(|value| value.node),
        Some(Node::AConst(constant)) if constant.isnull
    ))
}

/// The statement as an error message names it. The names are the names of
/// PostgreSQL's plpgsql_stmt_typename.
fn statement_name(statement: &StatementNode) -> &'static str {
    match statement {
        StatementNode::StmtBlock(_) => "a nested block",
        StatementNode::StmtAssign(_) => "an assignment",
        StatementNode::StmtIf(_) => "IF",
        StatementNode::StmtCase(_) => "CASE",
        StatementNode::StmtLoop(_) => "LOOP",
        StatementNode::StmtWhile(_) => "WHILE",
        StatementNode::StmtFori(_) => "FOR with an integer loop variable",
        StatementNode::StmtFors(_) => "FOR over SELECT rows",
        StatementNode::StmtForc(_) => "FOR over a cursor",
        StatementNode::StmtForeachA(_) => "FOREACH over an array",
        StatementNode::StmtExit(exit) if exit.is_exit => "EXIT",
        StatementNode::StmtExit(_) => "CONTINUE",
        StatementNode::StmtReturn(_) => "RETURN",
        StatementNode::StmtReturnNext(_) => "RETURN NEXT",
        StatementNode::StmtReturnQuery(_) => "RETURN QUERY",
        StatementNode::StmtRaise(_) => "RAISE",
        StatementNode::StmtAssert(_) => "ASSERT",
        StatementNode::StmtExecsql(_) => "an SQL statement",
        StatementNode::StmtDynexecute(_) => "EXECUTE",
        StatementNode::StmtDynfors(_) => "FOR over an EXECUTE statement",
        StatementNode::StmtGetdiag(diagnostics) if diagnostics.is_stacked => {
            "GET STACKED DIAGNOSTICS"
        }
        StatementNode::StmtGetdiag(_) => "GET DIAGNOSTICS",
        StatementNode::StmtOpen(_) => "OPEN",
        StatementNode::StmtFetch(fetch) if fetch.is_move => "MOVE",
        StatementNode::StmtFetch(_) => "FETCH",
        StatementNode::StmtClose(_) => "CLOSE",
        StatementNode::StmtPerform(_) => "PERFORM",
        StatementNode::StmtCall(call) if call.is_call => "CALL",
        StatementNode::StmtCall(_) => "DO",
        StatementNode::StmtCommit(_) => "COMMIT",
        StatementNode::StmtRollback(_) => "ROLLBACK",
    }
}

/// The expressions of the body of a trigger function. The fields of an
/// [Expression] are private, so that the frontend gives the builder of the
/// body only an expression that [Expression::checked] checked.
mod expression {
    use turso_core::ast::{self, TriggerEvent};
    use turso_core::{Result, WalkControl};
    use turso_pg_parser::pg_query::protobuf::PLpgSqlPromiseType;
    use turso_pg_parser::translator::FunctionVolatility;

    use super::{field_of, no_field, BodyScope, Row, RowField, TriggerScope, TriggerValues};
    use crate::error::{not_supported, sql_parse_error};
    use crate::functions::quote::quote_literal_cstr;

    /// An expression of the body of a trigger function, such as the value of
    /// an assignment.
    #[derive(Debug, Clone)]
    pub(super) struct Expression {
        /// The expression, in which `NEW.x` and `OLD.x` are qualified names.
        /// The builder of the body reads them as the columns of the rows of
        /// the trigger.
        expr: ast::Expr,
        /// The fields of NEW and OLD that the expression reads, in the order
        /// of the text.
        reads: Vec<RowField>,
        /// Whether the expression has a subquery.
        has_subquery: bool,
        /// The variables that the expression reads, with the names that it
        /// writes them with, such as `x` or `b.x`. [Expression::checked]
        /// writes a read of each in place of its name.
        variables: Vec<(Vec<String>, VariableRead)>,
    }

    /// A variable that an expression reads.
    #[derive(Debug, Clone, Copy)]
    pub(super) enum VariableRead {
        /// A variable that a block declares, with the number of its datum.
        Declared(i32),
        /// The TG_ variable with this datum and this promise. Its value is a
        /// constant, unless the body assigns it.
        Trigger(i32, PLpgSqlPromiseType),
    }

    impl Expression {
        pub(super) fn new(
            expr: ast::Expr,
            reads: Vec<RowField>,
            has_subquery: bool,
            variables: Vec<(Vec<String>, VariableRead)>,
        ) -> Self {
            Self {
                expr,
                reads,
                has_subquery,
                variables,
            }
        }

        /// The expression, for a trigger body in `scope` on `table`, with a
        /// read of each variable in the place of its name. Core compiles the
        /// body when it prepares a statement that fires the trigger, and the
        /// expression is checked then. PostgreSQL finds a field that NEW or
        /// OLD does not have when the expression runs. tursopg finds it when
        /// it prepares the statement, so that statement fails also when no
        /// row fires the trigger.
        pub(super) fn checked(&self, scope: &BodyScope<'_>) -> Result<ast::Expr> {
            if let Some(trigger) = scope.trigger {
                self.check_in_trigger(trigger)?;
            }
            if self.variables.is_empty() {
                return Ok(self.expr.clone());
            }
            // The walk does not enter queries. In a query, a name can also be
            // a column, so core finds what it reads (see
            // TriggerBodyBuilder::set_names).
            let mut value = self.expr.clone();
            turso_core::walk_expr_mut(&mut value, &mut |expr: &mut ast::Expr| {
                let read = match &*expr {
                    ast::Expr::Id(name) => self.read(&[name.as_str()]),
                    ast::Expr::Qualified(label, name) => {
                        self.read(&[label.as_str(), name.as_str()])
                    }
                    ast::Expr::Parameter(parameter) => {
                        self.read(&[&format!("${}", parameter.index)])
                    }
                    _ => None,
                };
                let Some(read) = read else {
                    return Ok(WalkControl::Continue);
                };
                *expr = match read {
                    VariableRead::Declared(dno) => scope.variable(dno).1.clone(),
                    VariableRead::Trigger(dno, promise) => {
                        match scope
                            .variables
                            .iter()
                            .find(|(variable, ..)| *variable == dno)
                        {
                            Some((_, _, read)) => read.clone(),
                            None => trigger_variable_value(promise, scope.trigger().values)?,
                        }
                    }
                };
                Ok(WalkControl::SkipChildren)
            })?;
            Ok(value)
        }

        /// The checks of [Self::checked] in the body of the trigger of `scope`.
        fn check_in_trigger(&self, scope: TriggerScope<'_>) -> Result<()> {
            let table = scope.table;
            let trigger = scope.values.trigger;
            let reads = self
                .reads
                .iter()
                .map(|read| {
                    if !read.has_datum {
                        return Err(no_field(read.row, &read.field));
                    }
                    Ok((read.row, field_of(table, read.row, &read.field)?))
                })
                .collect::<Result<Vec<_>>>()?;
            // In PostgreSQL, OLD is a NULL row in an INSERT trigger, and each
            // of its fields is NULL. The body of an INSERT trigger in core has
            // no OLD row.
            if trigger.event == TriggerEvent::Insert
                && reads.iter().any(|(row, _)| *row == Row::Old)
            {
                return Err(not_supported(format!(
                    "a read of OLD in BEFORE INSERT trigger \"{}\"",
                    trigger.name
                )));
            }
            // The same for NEW in a DELETE trigger.
            if trigger.event == TriggerEvent::Delete
                && reads.iter().any(|(row, _)| *row == Row::New)
            {
                return Err(not_supported(format!(
                    "a read of NEW in BEFORE DELETE trigger \"{}\"",
                    trigger.name
                )));
            }
            // FIXME(pg-triggers): In PostgreSQL, NEW holds NULL for a stored
            // generated column in a BEFORE trigger, because the statement
            // computes the column after its BEFORE triggers. In core, NEW holds
            // the value that the statement computed before the triggers. NEW
            // without these values replaces this refusal.
            if let Some((_, generated)) = reads
                .iter()
                .find(|(row, column)| *row == Row::New && column.is_generated())
            {
                return Err(not_supported(format!(
                    "a read of the generated column NEW.{} in trigger \"{}\"",
                    generated.name, trigger.name
                )));
            }
            // FIXME(pg-snapshot): A function that is not VOLATILE reads the
            // tables as the statement that fires the trigger found them, and
            // does not see the rows that the statement wrote before. A subquery
            // in core reads these rows. A subquery that reads the snapshot of
            // the statement replaces this refusal.
            let volatility = match scope.volatility {
                FunctionVolatility::Volatile => None,
                FunctionVolatility::Stable => Some("STABLE"),
                FunctionVolatility::Immutable => Some("IMMUTABLE"),
            };
            if let Some(volatility) = volatility.filter(|_| self.has_subquery) {
                return Err(not_supported(format!(
                    "a subquery in trigger \"{}\", whose function is {volatility},",
                    trigger.name
                )));
            }
            Ok(())
        }

        /// The expression for a statement whose names the expression has. A
        /// statement can read a table, as a subquery does.
        pub(super) fn of_statement(self) -> Self {
            Self {
                has_subquery: true,
                ..self
            }
        }

        /// What the expression reads with the names `names`, when they name
        /// a variable.
        fn read(&self, names: &[&str]) -> Option<VariableRead> {
            self.variables
                .iter()
                .find(|(variable, _)| {
                    variable
                        .iter()
                        .map(String::as_str)
                        .eq(names.iter().copied())
                })
                .map(|(_, read)| *read)
        }
    }

    /// The value of the TG_ variable with the promise `promise` for the
    /// trigger of `values`, as a constant of the type of the variable in
    /// PostgreSQL.
    pub(super) fn trigger_variable_value(
        promise: PLpgSqlPromiseType,
        values: &TriggerValues<'_>,
    ) -> Result<ast::Expr> {
        let text = |text: &str, ty: &str| format!("{}::pg_catalog.{ty}", quote_literal_cstr(text));
        let trigger = values.trigger;
        let constant = match promise {
            PLpgSqlPromiseType::PlpgsqlPromiseTgName => text(&trigger.name, "name"),
            // write_trigger_body asserts that the trigger is a BEFORE trigger
            // for each row.
            PLpgSqlPromiseType::PlpgsqlPromiseTgWhen => text("BEFORE", "text"),
            PLpgSqlPromiseType::PlpgsqlPromiseTgLevel => text("ROW", "text"),
            PLpgSqlPromiseType::PlpgsqlPromiseTgOp => {
                let op = match trigger.event {
                    TriggerEvent::Insert => "INSERT",
                    TriggerEvent::Update | TriggerEvent::UpdateOf(_) => "UPDATE",
                    TriggerEvent::Delete => "DELETE",
                };
                text(op, "text")
            }
            PLpgSqlPromiseType::PlpgsqlPromiseTgRelid => {
                format!("{}::pg_catalog.oid", values.table_oid)
            }
            PLpgSqlPromiseType::PlpgsqlPromiseTgTableName => text(values.table_name, "name"),
            PLpgSqlPromiseType::PlpgsqlPromiseTgTableSchema => text(values.schema_name, "name"),
            PLpgSqlPromiseType::PlpgsqlPromiseTgNargs => {
                format!("{}::pg_catalog.int4", values.arguments.len())
            }
            // TG_ARGV is NULL without arguments, and its first index is 0.
            PLpgSqlPromiseType::PlpgsqlPromiseTgArgv if values.arguments.is_empty() => {
                "NULL::pg_catalog.text[]".to_string()
            }
            PLpgSqlPromiseType::PlpgsqlPromiseTgArgv => {
                let mut array = format!("[0:{}]=", values.arguments.len() - 1);
                turso_pg_catalog::push_array(values.arguments, &mut array);
                text(&array, "text[]")
            }
            // TG_EVENT and TG_TAG are variables of an event trigger.
            PLpgSqlPromiseType::PlpgsqlPromiseTgEvent
            | PLpgSqlPromiseType::PlpgsqlPromiseTgTag
            | PLpgSqlPromiseType::PlpgsqlPromiseNone
            | PLpgSqlPromiseType::PlpgsqlPromiseTypeUndefined => {
                unreachable!("{promise:?} is not a TG_ variable of the trigger of a table")
            }
        };
        turso_pg_parser::translator::PostgreSQLTranslator::new()
            .translate_function_body(&format!("SELECT {constant}"))
            .map_err(sql_parse_error)
    }
}
