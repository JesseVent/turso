//! The statements that core carries to the frontend's catalog without looking into them.
//!
//! The frontend only parses such a statement. The catalog looks up its names and checks it in
//! [`CatalogStatement::emit`], which core calls each time it compiles the statement. So the checks
//! see the schema that the bytecode changes. When another connection changes the schema before
//! the statement gets the write lock, core compiles the statement again.

use turso_core::{ast, CmdContext, ProgramBuilder};
use turso_pg_parser::type_stmt::PgTypeStmt;

/// A parsed statement about an object that only the frontend's catalog knows.
pub(crate) enum CatalogStatement {
    Type(PgTypeStmt),
}

impl CatalogStatement {
    /// The engine's statement for this statement with the text `sql`.
    pub(crate) fn into_stmt(self, sql: String) -> ast::Stmt {
        ast::Stmt::DialectCatalog(ast::DialectStatement::new(sql, self))
    }

    /// Checks the statement and emits the bytecode that writes the catalog rows. Returns whether
    /// the statement changes the catalog.
    pub(crate) fn emit(
        &self,
        program: &mut ProgramBuilder,
        ctx: &CmdContext<'_>,
    ) -> turso_core::Result<bool> {
        match self {
            Self::Type(stmt) => crate::user_types::emit_type_statement(program, ctx, stmt),
        }
    }
}
