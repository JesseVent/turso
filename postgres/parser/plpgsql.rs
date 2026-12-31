//! Functions in PL/pgSQL.
//!
//! PostgreSQL compiles the body of a PL/pgSQL function when CREATE FUNCTION
//! runs. tursopg gives the statement to the PL/pgSQL compiler of PostgreSQL
//! that libpg_query contains, which gives the parse tree of the function.
//! The frontend decides from the tree which bodies tursopg can run.

use pg_query::protobuf::{
    a_const, node, Node, PLpgSqlExpr, PLpgSqlFunction, SelectStmt, SubLink, SubLinkType,
};
use turso_ast as ast;

use crate::pg_query;
use crate::translator::{one_selected_value, one_value, PostgreSQLTranslator};
use crate::ParseError;

/// The parse tree that the PL/pgSQL compiler of PostgreSQL gives for the
/// function of the CREATE FUNCTION statement `sql`.
// FIXME(pg-sqlstate): libpg_query gives the message of a compile error, but
// not its SQLSTATE and its hint, so a function that does not compile gets
// feature_not_supported. An error of libpg_query that holds its SQLSTATE and
// its hint would give the error of PostgreSQL.
pub(crate) fn compile(sql: &str) -> Result<PLpgSqlFunction, ParseError> {
    let result = pg_query::parse_plpgsql_protobuf(sql).map_err(|error| {
        let message = match error {
            pg_query::Error::Parse(message) => message,
            other => other.to_string(),
        };
        ParseError::not_supported(format!(
            "a PL/pgSQL function that does not compile ({message})"
        ))
    })?;
    let mut functions = result.functions.into_iter();
    let (Some(function), None) = (functions.next(), functions.next()) else {
        return Err(ParseError::internal_error(
            "the statement does not define one PL/pgSQL function",
        ));
    };
    function
        .function
        .ok_or_else(|| ParseError::internal_error("the statement defines no PL/pgSQL function"))
}

/// Refuses a RAISE in `body`, the text of a PL/pgSQL function, whose format
/// is an empty string and that has options of USING, such as
/// `RAISE EXCEPTION '' USING MESSAGE = 'm'`.
// FIXME(pg-plpgsql-tree): the tree of the PL/pgSQL compiler in libpg_query
// gives an empty format as no format, so the frontend reads this RAISE as
// `RAISE EXCEPTION USING MESSAGE = 'm'`, where PostgreSQL fails with 42601
// because MESSAGE comes two times. The SQL tokens of the body show the
// format. A tree that keeps an empty format apart from no format replaces
// this scan.
pub(crate) fn refuse_empty_format_before_using(body: &str) -> Result<(), ParseError> {
    use pg_query::protobuf::Token;
    let tokens = pg_query::scan_tokens(body).map_err(crate::parse_error)?;
    let tokens: Vec<_> = tokens
        .iter()
        .filter(|token| !matches!(token.token(), Token::SqlComment | Token::CComment))
        .collect();
    let text = |index: usize| {
        tokens.get(index).map(|token| {
            (
                token.token(),
                &body[token.start as usize..token.end as usize],
            )
        })
    };
    for index in 0..tokens.len() {
        if !text(index).is_some_and(|(_, word)| word.eq_ignore_ascii_case("raise")) {
            continue;
        }
        // The level of the RAISE comes before the format.
        let mut format = index + 1;
        if text(format).is_some_and(|(_, word)| {
            ["exception", "warning", "notice", "info", "log", "debug"]
                .iter()
                .any(|level| word.eq_ignore_ascii_case(level))
        }) {
            format += 1;
        }
        let empty_format = text(format)
            .is_some_and(|(token, word)| token == Token::Sconst && is_empty_string(word));
        if empty_format && text(format + 1).is_some_and(|(token, _)| token == Token::Using) {
            return Err(ParseError::not_supported(
                "a RAISE with an empty format and USING",
            ));
        }
    }
    Ok(())
}

/// Refuses a declaration of a PL/pgSQL body that the tree of the PL/pgSQL
/// compiler does not show whole: ALIAS FOR, a type with a modifier, such as
/// varchar(3) or char, which is char(1), and COLLATE. The SQL tokens of the
/// body show them.
// FIXME(pg-plpgsql-tree): libpg_query makes no variable for ALIAS FOR, and
// keeps neither the modifier of a type nor the collation of COLLATE. A tree
// that keeps them replaces this scan.
pub(crate) fn refuse_lossy_declarations(body: &str) -> Result<(), ParseError> {
    use pg_query::protobuf::Token;
    let tokens = pg_query::scan_tokens(body).map_err(crate::parse_error)?;
    let tokens: Vec<_> = tokens
        .iter()
        .filter(|token| !matches!(token.token(), Token::SqlComment | Token::CComment))
        .collect();
    let mut index = 0;
    while index < tokens.len() {
        if tokens[index].token() != Token::Declare {
            index += 1;
            continue;
        }
        index += 1;
        // The declarations of the section end at BEGIN. Each ends with a
        // semicolon outside parentheses.
        while index < tokens.len() && tokens[index].token() != Token::BeginP {
            let start = index;
            let mut depth = 0;
            while let Some(token) = tokens.get(index) {
                match token.token() {
                    Token::Ascii40 => depth += 1,
                    Token::Ascii41 => depth -= 1,
                    Token::Ascii59 if depth == 0 => break,
                    _ => {}
                }
                index += 1;
            }
            let declaration: Vec<_> = tokens[start..index]
                .iter()
                .map(|token| {
                    let text = &body[token.start as usize..token.end as usize];
                    (token.token(), token.start as usize, text)
                })
                .collect();
            refuse_lossy_declaration(body, &declaration)?;
            index += 1;
        }
    }
    Ok(())
}

/// Refuses `declaration`, the tokens of one declaration of `body` with their
/// starts and their texts, when the tree of the PL/pgSQL compiler does not
/// show it whole (see [refuse_lossy_declarations]).
fn refuse_lossy_declaration(
    body: &str,
    declaration: &[(pg_query::protobuf::Token, usize, &str)],
) -> Result<(), ParseError> {
    use pg_query::protobuf::Token;
    let word = |index: usize, word: &str| {
        declaration
            .get(index)
            .is_some_and(|(_, _, text)| text.eq_ignore_ascii_case(word))
    };
    // The name comes first, then ALIAS, CONSTANT or the type.
    if word(1, "alias") {
        return Err(ParseError::not_supported(
            "ALIAS FOR in a PL/pgSQL function",
        ));
    }
    let start = if word(1, "constant") { 2 } else { 1 };
    // A cursor has a query, not a type. The frontend refuses it.
    if declaration
        .iter()
        .any(|(token, _, _)| *token == Token::Cursor)
    {
        return Ok(());
    }
    let end = declaration[start..]
        .iter()
        .position(|(token, _, _)| {
            matches!(
                token,
                Token::Collate | Token::Not | Token::Default | Token::ColonEquals | Token::Ascii61
            )
        })
        .map_or(declaration.len(), |position| start + position);
    if declaration[end..]
        .first()
        .is_some_and(|(token, _, _)| *token == Token::Collate)
    {
        return Err(ParseError::not_supported(
            "COLLATE in a declaration in a PL/pgSQL function",
        ));
    }
    let (Some((_, type_start, _)), Some((_, last_start, last))) =
        (declaration.get(start), declaration.get(end.wrapping_sub(1)))
    else {
        return Ok(());
    };
    let type_name = &body[*type_start..last_start + last.len()];
    // The compiler reads a %TYPE type itself.
    if declaration[start..end]
        .iter()
        .any(|(token, _, _)| *token == Token::Ascii37)
    {
        return Ok(());
    }
    // The SQL parser gives the modifier, such as the 3 of varchar(3) and
    // the 1 of char.
    let Ok(parsed) = crate::parse(&format!("SELECT NULL::{type_name}")) else {
        return Ok(());
    };
    let has_modifier = matches!(
        one_selected_value(&parsed).and_then(|value| value.node.as_ref()),
        Some(node::Node::TypeCast(cast))
            if cast.type_name.as_ref().is_some_and(|name| !name.typmods.is_empty())
    );
    if has_modifier {
        return Err(ParseError::not_supported(format!(
            "a variable of the type {type_name}, which has a type modifier, in a PL/pgSQL \
             function"
        )));
    }
    Ok(())
}

/// Whether `literal`, the text of a string constant, is an empty string. The
/// parser reads the constant, also one whose quoted parts on separate lines
/// join into one string.
fn is_empty_string(literal: &str) -> bool {
    let Ok(parsed) = crate::parse(&format!("SELECT {literal}")) else {
        return false;
    };
    matches!(
        one_selected_value(&parsed).and_then(|value| value.node.as_ref()),
        Some(node::Node::AConst(constant))
            if matches!(&constant.val, Some(a_const::Val::Sval(text)) if text.sval.is_empty())
    )
}

/// The SQL statement `expr` of a function in PL/pgSQL, as the parser reads it
/// and as the translator translates it: a SELECT, INSERT, UPDATE or DELETE.
/// None for a statement of another kind, such as CREATE TABLE.
pub fn statement(expr: &PLpgSqlExpr) -> Result<Option<(Node, ast::Stmt)>, ParseError> {
    let parsed = parse(expr)?;
    let node = match parsed.protobuf.stmts.as_slice() {
        [statement] => statement.stmt.as_deref(),
        _ => None,
    };
    let Some(node) = node.filter(|node| {
        matches!(
            node.node,
            Some(
                node::Node::SelectStmt(_)
                    | node::Node::InsertStmt(_)
                    | node::Node::UpdateStmt(_)
                    | node::Node::DeleteStmt(_)
            )
        )
    }) else {
        return Ok(None);
    };
    let statement = PostgreSQLTranslator::new().translate(&parsed)?;
    let is_query = matches!(
        statement,
        ast::Stmt::Select(_)
            | ast::Stmt::Insert { .. }
            | ast::Stmt::Update(_)
            | ast::Stmt::Delete { .. }
    );
    Ok(is_query.then(|| (node.clone(), statement)))
}

/// The query `select` as an expression: the one value of its one row, or NULL
/// when it has no row. PL/pgSQL reads `x := a FROM t` and `RETURN a FROM t` so.
fn query_value(select: &SelectStmt) -> Result<(Node, ast::Expr), ParseError> {
    let node = Node {
        node: Some(node::Node::SubLink(Box::new(SubLink {
            sub_link_type: SubLinkType::ExprSublink.into(),
            subselect: Some(Box::new(Node {
                node: Some(node::Node::SelectStmt(Box::new(select.clone()))),
            })),
            ..SubLink::default()
        }))),
    };
    let value = PostgreSQLTranslator::new().translate_expr(&node)?;
    Ok((node, value))
}

/// [selected_value], as the parser reads it and as the translator translates
/// it. An expression that is a query with FROM or another clause is a
/// subquery.
pub fn value(expr: &PLpgSqlExpr) -> Result<Option<(Node, ast::Expr)>, ParseError> {
    let Some(node) = selected_value(expr)? else {
        let parsed = parse(expr)?;
        let statement = match parsed.protobuf.stmts.as_slice() {
            [statement] => statement.stmt.as_ref().and_then(|stmt| stmt.node.as_ref()),
            _ => None,
        };
        return match statement {
            Some(node::Node::SelectStmt(select)) if select.target_list.len() == 1 => {
                query_value(select).map(Some)
            }
            _ => Ok(None),
        };
    };
    let value = PostgreSQLTranslator::new().translate_expr(&node)?;
    Ok(Some((node, value)))
}

/// The one value that the expression `expr` of a PL/pgSQL statement selects.
/// The expression is the target list of a SELECT, and can have the other
/// clauses of a SELECT: `RETURN NULL FROM t` runs a query. Gives None for
/// such an expression.
pub fn selected_value(expr: &PLpgSqlExpr) -> Result<Option<Node>, ParseError> {
    Ok(one_selected_value(&parse(expr)?).cloned())
}

/// An assignment statement of PL/pgSQL, such as `NEW.b := NEW.a * 10`, as
/// the parser reads its expression. The PL/pgSQL compiler gives the variable
/// or the field that the assignment sets.
pub struct Assignment {
    /// The part of the target after the variable or the field that the
    /// compiler gives: the subscript `[1]` in `NEW.a[1] := 2`, or the name
    /// `b` in `NEW.a.b := 2`. Empty when the assignment sets the whole
    /// variable or field.
    pub indirection: Vec<Node>,
    /// The value, as the parser reads it and as the translator translates
    /// it. A query with other clauses than its one value, as in
    /// `NEW.b := v FROM t`, is a subquery. None for more than one value.
    pub value: Option<(Node, ast::Expr)>,
}

/// Reads the expression `expr` of an assignment statement of PL/pgSQL.
pub fn assignment(expr: &PLpgSqlExpr) -> Result<Assignment, ParseError> {
    let parsed = parse(expr)?;
    let statement = match parsed.protobuf.stmts.as_slice() {
        [statement] => statement.stmt.as_ref().and_then(|stmt| stmt.node.as_ref()),
        _ => None,
    };
    let Some(node::Node::PlassignStmt(assignment)) = statement else {
        return Err(ParseError::internal_error(format!(
            "the PL/pgSQL assignment {:?} does not parse as an assignment",
            expr.query
        )));
    };
    // The target is the name of a variable, the names of the fields after
    // it, and subscripts. The compiler found the variable or the field of
    // the first `nnames` names.
    let names = usize::try_from(assignment.nnames - 1).ok();
    let Some(indirection) = names.and_then(|names| assignment.indirection.get(names..)) else {
        return Err(ParseError::internal_error(format!(
            "the PL/pgSQL assignment {:?} has fewer names than the compiler found",
            expr.query
        )));
    };
    let value = match assignment.val.as_deref().and_then(one_value) {
        Some(value) => Some((
            value.clone(),
            PostgreSQLTranslator::new().translate_expr(value)?,
        )),
        None => match assignment.val.as_deref() {
            Some(select) if select.target_list.len() == 1 => Some(query_value(select)?),
            _ => None,
        },
    };
    Ok(Assignment {
        indirection: indirection.to_vec(),
        value,
    })
}

/// The parse tree of the expression `expr` of a PL/pgSQL statement. The
/// compiler checked the syntax of the expression, and gives the mode that
/// parses it.
fn parse(expr: &PLpgSqlExpr) -> Result<pg_query::ParseResult, ParseError> {
    pg_query::parse(&expr.query, expr.parse_mode).map_err(|error| match error {
        // The parse tree of a deep expression nests more deeply than its
        // decoder accepts.
        pg_query::Error::Decode(_) => crate::parse_error(error),
        error => ParseError::internal_error(format!(
            "the PL/pgSQL expression {:?} does not parse: {error}",
            expr.query
        )),
    })
}

#[cfg(test)]
mod tests {
    use super::{refuse_empty_format_before_using, refuse_lossy_declarations};

    #[test]
    fn a_declaration_that_the_tree_does_not_show_whole_is_refused() {
        for body in [
            "DECLARE x varchar(3); BEGIN END",
            "DECLARE x char; BEGIN END",
            "DECLARE x CONSTANT numeric(5, 2) := 1; BEGIN END",
            "DECLARE x interval day; BEGIN END",
            "DECLARE n ALIAS FOR new; BEGIN END",
            "DECLARE x text COLLATE \"C\"; BEGIN END",
            "DECLARE x int; BEGIN DECLARE y bit; BEGIN END; END",
            "DECLARE x int := length('a;b'); y character(2); BEGIN END",
        ] {
            assert!(refuse_lossy_declarations(body).is_err(), "{body}");
        }
        for body in [
            "DECLARE x int := length('abc'); y int[] := ARRAY[1]; BEGIN END",
            "DECLARE x double precision DEFAULT 1; y text NOT NULL := 'a'; BEGIN END",
            "DECLARE x timestamp with time zone; y bpchar; z varchar = 'b'; BEGIN END",
            "DECLARE x t.a%TYPE; c CURSOR FOR SELECT a FROM t(1); BEGIN END",
            "DECLARE BEGIN NEW.a := length('x'); END",
        ] {
            assert!(refuse_lossy_declarations(body).is_ok(), "{body}");
        }
    }

    #[test]
    fn a_raise_with_an_empty_format_before_using_is_refused() {
        for body in [
            "BEGIN RAISE EXCEPTION '' USING MESSAGE = 'm'; END",
            "BEGIN RAISE E'' USING HINT = 'h'; END",
            "BEGIN raise notice $x$$x$ /* a comment */ USING DETAIL = 'd'; END",
            "BEGIN RAISE EXCEPTION ''\n'' USING MESSAGE = 'm'; END",
            "BEGIN RAISE EXCEPTION E'' -- a comment\n  '' USING MESSAGE = 'm'; END",
        ] {
            assert!(refuse_empty_format_before_using(body).is_err(), "{body}");
        }
        for body in [
            "BEGIN RAISE EXCEPTION USING MESSAGE = 'm'; END",
            "BEGIN RAISE EXCEPTION 'x' USING HINT = 'h'; END",
            "BEGIN RAISE EXCEPTION '$$$$' USING HINT = 'h'; END",
            "BEGIN RAISE EXCEPTION ''\n'x' USING HINT = 'h'; END",
            "BEGIN RAISE EXCEPTION '' -- a comment\r'x' USING HINT = 'h'; END",
            "BEGIN RAISE EXCEPTION '''' USING HINT = 'h'; END",
            "BEGIN RAISE EXCEPTION ''; END",
            "BEGIN NEW.raise := ''; RETURN NEW; END",
        ] {
            assert!(refuse_empty_format_before_using(body).is_ok(), "{body}");
        }
    }
}
