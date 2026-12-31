// Translated from PostgreSQL 18.4, src/backend/catalog/pg_proc.c. See licenses/postgres-license.md.

//! The checks that PostgreSQL makes on a function's declared types when it creates the
//! function (catalog/pg_proc.c).

use turso_pg_parser::errcodes;

use crate::functions::error::Report;
use crate::functions::lsyscache::{
    format_type_be, get_typtype, ANYCOMPATIBLEMULTIRANGEOID, ANYCOMPATIBLERANGEOID,
    ANYMULTIRANGEOID, ANYRANGEOID, RECORDOID, TYPTYPE_BASE, TYPTYPE_DOMAIN, TYPTYPE_ENUM,
    TYPTYPE_MULTIRANGE, TYPTYPE_PSEUDO, TYPTYPE_RANGE,
};
use crate::typing::catalog::Oid;
use crate::typing::oids::*;
use crate::typing::typer::TyperState;
use turso_core::Result;

impl TyperState {
    /// The checks of `ProcedureCreate` on a new function's types. They run before the
    /// lookup of a function with the same name.
    pub(crate) fn check_procedure_signature(
        &self,
        return_type: Oid,
        argument_types: &[Oid],
    ) -> Result<()> {
        if let Some(detail) = self.check_valid_polymorphic_signature(return_type, argument_types)? {
            return Err(Report::new(
                errcodes::ERRCODE_INVALID_FUNCTION_DEFINITION,
                "cannot determine result data type",
            )
            .detail(detail)
            .into());
        }
        if return_type == INTERNALOID && !argument_types.contains(&INTERNALOID) {
            return Err(Report::new(
                errcodes::ERRCODE_INVALID_FUNCTION_DEFINITION,
                "unsafe use of pseudo-type \"internal\"",
            )
            .detail("A result of type internal requires at least one input of type internal.")
            .into());
        }
        Ok(())
    }

    /// The checks of `fmgr_sql_validator` on a new SQL function's types.
    /// Returns true for a polymorphic parameter: then the body is not analyzed.
    pub(crate) fn check_sql_function_types(
        &self,
        return_type: Oid,
        argument_types: &[Oid],
    ) -> Result<bool> {
        if get_typtype(self, return_type)? == TYPTYPE_PSEUDO
            && return_type != RECORDOID
            && return_type != VOIDOID
            && !is_polymorphic_type(return_type)
        {
            return Err(Report::new(
                errcodes::ERRCODE_INVALID_FUNCTION_DEFINITION,
                format!(
                    "SQL functions cannot return type {}",
                    format_type_be(self, return_type)?
                ),
            )
            .into());
        }
        let mut has_polymorphic_argument = false;
        for &argument_type in argument_types {
            if get_typtype(self, argument_type)? == TYPTYPE_PSEUDO {
                if !is_polymorphic_type(argument_type) {
                    return Err(Report::new(
                        errcodes::ERRCODE_INVALID_FUNCTION_DEFINITION,
                        format!(
                            "SQL functions cannot have arguments of type {}",
                            format_type_be(self, argument_type)?
                        ),
                    )
                    .into());
                }
                has_polymorphic_argument = true;
            }
        }
        Ok(has_polymorphic_argument)
    }

    /// The checks of `plpgsql_validator` on the types of a new function in PL/pgSQL that is not
    /// a trigger function. Refuses the types that tursopg cannot keep in a variable of the body.
    pub(crate) fn check_plpgsql_function_types(
        &self,
        return_type: Oid,
        argument_types: &[Oid],
    ) -> Result<()> {
        if get_typtype(self, return_type)? == TYPTYPE_PSEUDO
            && return_type != RECORDOID
            && return_type != VOIDOID
            && !is_polymorphic_type(return_type)
        {
            return Err(Report::new(
                errcodes::ERRCODE_FEATURE_NOT_SUPPORTED,
                format!(
                    "PL/pgSQL functions cannot return type {}",
                    format_type_be(self, return_type)?
                ),
            )
            .into());
        }
        for &ty in argument_types.iter().chain([&return_type]) {
            let is_scalar = matches!(
                get_typtype(self, ty)?,
                TYPTYPE_BASE | TYPTYPE_DOMAIN | TYPTYPE_ENUM | TYPTYPE_RANGE | TYPTYPE_MULTIRANGE
            );
            if !is_scalar && ty != VOIDOID {
                return Err(Report::unsupported(format!(
                    "a PL/pgSQL function with a value of type {} is not supported",
                    format_type_be(self, ty)?
                ))
                .into());
            }
        }
        Ok(())
    }

    /// Port of `check_valid_polymorphic_signature`.
    fn check_valid_polymorphic_signature(
        &self,
        return_type: Oid,
        argument_types: &[Oid],
    ) -> Result<Option<String>> {
        let (found, inputs) = if matches!(return_type, ANYRANGEOID | ANYMULTIRANGEOID) {
            (
                argument_types
                    .iter()
                    .any(|&ty| matches!(ty, ANYRANGEOID | ANYMULTIRANGEOID)),
                "anyrange or anymultirange",
            )
        } else if matches!(
            return_type,
            ANYCOMPATIBLERANGEOID | ANYCOMPATIBLEMULTIRANGEOID
        ) {
            (
                argument_types
                    .iter()
                    .any(|&ty| matches!(ty, ANYCOMPATIBLERANGEOID | ANYCOMPATIBLEMULTIRANGEOID)),
                "anycompatiblerange or anycompatiblemultirange",
            )
        } else if is_polymorphic_type_family1(return_type) {
            (
                argument_types
                    .iter()
                    .any(|&ty| is_polymorphic_type_family1(ty)),
                "anyelement, anyarray, anynonarray, anyenum, anyrange, or anymultirange",
            )
        } else if is_polymorphic_type_family2(return_type) {
            (
                argument_types
                    .iter()
                    .any(|&ty| is_polymorphic_type_family2(ty)),
                "anycompatible, anycompatiblearray, anycompatiblenonarray, anycompatiblerange, \
                 or anycompatiblemultirange",
            )
        } else {
            return Ok(None);
        };
        if found {
            return Ok(None);
        }
        Ok(Some(format!(
            "A result of type {} requires at least one input of type {inputs}.",
            format_type_be(self, return_type)?
        )))
    }
}
