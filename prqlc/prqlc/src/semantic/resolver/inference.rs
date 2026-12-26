use itertools::Itertools;

use super::Resolver;
use crate::ir::decl::{Decl, TableDecl, TableExpr};
use crate::ir::pl::{Lineage, LineageColumn, LineageInput};
use crate::pr::{Ident, Ty, TyTupleField};
use crate::semantic::{NS_DEFAULT_DB, NS_INFER};
use crate::Result;

impl Resolver<'_> {
    pub fn infer_table_column(
        &mut self,
        table_ident: &Ident,
        col_name: &str,
    ) -> Result<(), String> {
        let table = self.root_mod.module.get_mut(table_ident).unwrap();
        let table_decl = table.kind.as_table_decl_mut().unwrap();

        let Some(columns) = table_decl.ty.as_mut().and_then(|t| t.as_relation_mut()) else {
            return Err(format!("Variable {table_ident} is not a relation."));
        };

        let has_wildcard = columns
            .iter()
            .any(|c| matches!(c, TyTupleField::Wildcard(_)));
        if !has_wildcard {
            return Err(format!("Table {table_ident} does not have wildcard."));
        }

        let exists = columns.iter().any(|c| match c {
            TyTupleField::Single(Some(n), _) => n == col_name,
            _ => false,
        });
        if exists {
            return Ok(());
        }

        columns.push(TyTupleField::Single(Some(col_name.to_string()), None));

        // also add into input tables of this table expression
        let table = self.root_mod.module.get(table_ident).unwrap();
        let table_decl = table.kind.as_table_decl().unwrap();
        if let TableExpr::RelationVar(expr) = &table_decl.expr {
            if let Some(frame) = &expr.lineage {
                let wildcard_inputs = (frame.columns.iter())
                    .filter_map(|c| frame.find_input(*c.as_all()?.0))
                    .map(|input| input.table.clone())
                    .collect_vec();

                let Some((source, others)) = wildcard_inputs.split_first() else {
                    return Err(format!(
                        "Cannot infer where {table_ident}.{col_name} is from"
                    ));
                };

                // When several sources have wildcards, the column could come
                // from any of them. The CTE selects all of their columns, so
                // charging it to the first one still produces valid SQL and
                // the database resolves the name (#4723). But if another one is
                // known to have the column, nothing says that the first one does.
                if !others.iter().any(|t| self.has_column(t, col_name)) {
                    self.infer_table_column(source, col_name)?;
                }
            }
        }

        Ok(())
    }

    /// Whether a table is known to have a column: an s-string lists it, or the query
    /// has referred to it before.
    fn has_column(&self, table_ident: &Ident, col_name: &str) -> bool {
        if let Some(columns) = self.sql_columns.get(table_ident) {
            return columns.iter().any(|c| c == col_name);
        }
        let table = self.root_mod.module.get(table_ident).unwrap();
        let Some(table) = table.kind.as_table_decl() else {
            return false;
        };
        let TableExpr::RelationVar(expr) = &table.expr else {
            let columns = table.ty.as_ref().and_then(|t| t.as_relation());
            return columns.is_some_and(|columns| {
                (columns.iter())
                    .any(|c| matches!(c, TyTupleField::Single(Some(n), _) if n == col_name))
            });
        };
        let Some(frame) = &expr.lineage else {
            return false;
        };
        (frame.columns.iter())
            .filter_map(|c| frame.find_input(*c.as_all()?.0))
            .any(|input| self.has_column(&input.table, col_name))
    }

    /// Converts a identifier that points to a table declaration to lineage of that table.
    pub fn lineage_of_table_decl(
        &mut self,
        table_fq: &Ident,
        input_name: String,
        input_id: usize,
    ) -> Lineage {
        let table_decl = self.root_mod.module.get(table_fq).unwrap();
        let TableDecl { ty, .. } = table_decl.kind.as_table_decl().unwrap();

        // A CTE stays the input here, so that column inference reaches the
        // CTE's own declaration and from there its wildcard source. Tracing a
        // CTE back to its source tables happens when reporting lineage, in
        // `semantic::reporting::trace_inputs_to_source_tables`.
        let inputs = vec![LineageInput {
            id: input_id,
            name: input_name.clone(),
            table: table_fq.clone(),
            leading: Vec::new(),
        }];

        // TODO: can this panic?
        let columns = ty.as_ref().unwrap().as_relation().unwrap();

        let mut instance_frame = Lineage {
            inputs,
            columns: Vec::new(),
            ..Default::default()
        };

        for col in columns {
            let col = match col {
                TyTupleField::Wildcard(_) => LineageColumn::All {
                    input_id,
                    except: columns
                        .iter()
                        .flat_map(|c| c.as_single().map(|x| x.0).cloned().flatten())
                        .collect(),
                },
                TyTupleField::Single(col_name, _) => LineageColumn::Single {
                    name: col_name
                        .clone()
                        .map(|col_name| Ident::from_path(vec![input_name.clone(), col_name])),
                    target_id: input_id,
                    target_name: col_name.clone(),
                },
            };
            instance_frame.columns.push(col);
        }

        log::debug!("instanced table {table_fq} as {instance_frame:?}");
        instance_frame
    }

    /// Declares a new table for a relation literal.
    /// This is needed for column inference to work properly.
    pub(super) fn declare_table_for_literal(
        &mut self,
        input_id: usize,
        columns: Option<Vec<TyTupleField>>,
        name_hint: Option<String>,
    ) -> Lineage {
        log::debug!("declare_table_for_literal: {input_id:?} {columns:?} {name_hint:?}");

        let id = input_id;
        let global_name = format!("_literal_{id}");

        // declare a new table in the `default_db` module
        let default_db_ident = Ident::from_name(NS_DEFAULT_DB);
        let default_db = self.root_mod.module.get_mut(&default_db_ident).unwrap();
        let default_db = default_db.kind.as_module_mut().unwrap();

        let infer_default = default_db.get(&Ident::from_name(NS_INFER)).unwrap().clone();
        let mut infer_default = *infer_default.kind.into_infer().unwrap();

        let table_decl = infer_default.as_table_decl_mut().unwrap();
        table_decl.expr = TableExpr::None;

        if let Some(columns) = columns {
            table_decl.ty = Some(Ty::relation(columns));
        }

        default_db
            .names
            .insert(global_name.clone(), Decl::from(infer_default));

        // produce a frame of that table
        let input_name = name_hint.unwrap_or_else(|| global_name.clone());
        let table_fq = default_db_ident + Ident::from_name(global_name);
        self.lineage_of_table_decl(&table_fq, input_name, id)
    }
}
