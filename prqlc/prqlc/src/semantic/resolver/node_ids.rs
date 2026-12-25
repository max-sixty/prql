//! Ids of nodes in resolved relations.
//!
//! References to columns go by the ids of nodes. A function that uses a relation
//! param more than once gets copies of one resolved relation, so before two of
//! these are combined, one of them needs ids of its own.

use std::collections::{HashMap, HashSet};

use itertools::Itertools;

use super::Resolver;
use crate::ir::pl::*;
use crate::semantic::NS_THAT;
use crate::Result;

/// New ids of nodes, by their old ids.
pub(super) type NewIds = HashMap<usize, usize>;

impl Resolver<'_> {
    /// Makes sure that the two relations of a `join` or an `append` don't share
    /// nodes, by giving each shared node a new id in one of them. Returns the new ids
    /// of nodes in `with`.
    ///
    /// Arguments of a function might already refer to the old ids, for example to a
    /// column of its relation param. So the old id stays where that column can be
    /// seen: in `input`, unless only `with` still has it.
    ///
    /// If `input` depends on the input of an enclosing pipeline, that needs new ids
    /// too. It can't be reached from here, so they are left in `pipeline_input_ids`.
    pub(super) fn separate_shared_nodes(
        &mut self,
        with: &mut Expr,
        input: &mut Expr,
        is_join: bool,
    ) -> Result<NewIds> {
        let with_nodes = nodes(with)?;
        let input_nodes = nodes(input)?;
        let input_columns = visible_columns(input, &input_nodes);

        // the columns of `with` that `input` doesn't have, if they can be seen later
        let only_in_with: HashSet<usize> = visible_columns(with, &with_nodes)
            .into_iter()
            .filter(|column| {
                let all = (column.0, None);
                is_join && !input_columns.contains(column) && !input_columns.contains(&all)
            })
            .map(|(id, _)| id)
            .collect();

        let mut new_in_with = NewIds::new();
        let mut new_in_input = NewIds::new();

        // sorted, so the new ids are deterministic
        for old in with_nodes.into_keys().sorted() {
            let pipeline_input_id = self.pipeline_input_ids.get_mut(&old);
            if pipeline_input_id.is_none() && !input_nodes.contains_key(&old) {
                continue;
            }

            let new = self.id.gen();
            if only_in_with.contains(&old) {
                if let Some(id) = pipeline_input_id {
                    id.get_or_insert(new);
                }
                new_in_input.insert(old, new);
            } else {
                new_in_with.insert(old, new);
            }
            if let Some(span) = self.root_mod.span_map.get(&old).copied() {
                self.root_mod.span_map.insert(new, span);
            }
        }

        for (relation, new_ids) in [(with, &new_in_with), (input, &new_in_input)] {
            if !new_ids.is_empty() {
                *relation = RelationIdReplacer(new_ids).fold_expr(relation.clone())?;
            }
        }
        Ok(new_in_with)
    }
}

/// Columns that can be seen in a relation, as the id of the node that defines them and
/// their name. A column that's only passed on, such as by a `select`, is also listed for
/// the nodes it comes from. All columns of a relation together don't have a name, and
/// what they exclude is ignored.
fn visible_columns(relation: &Expr, nodes: &Nodes) -> HashSet<(usize, Option<String>)> {
    let mut visible = HashSet::new();
    for column in relation.lineage.iter().flat_map(|lineage| &lineage.columns) {
        let (mut id, name) = match column {
            LineageColumn::Single {
                name,
                target_id,
                target_name,
            } => {
                let name = name.as_ref().map(|ident| &ident.name);
                (*target_id, target_name.as_ref().or(name).cloned())
            }
            LineageColumn::All { input_id, .. } => (*input_id, None),
        };
        while visible.insert((id, name.clone())) {
            match nodes.get(&id) {
                Some(Some((target_id, target))) if Some(target) == name.as_ref() => id = *target_id,
                _ => break,
            }
        }
    }
    visible
}

/// Nodes by id. If a node is a reference to a column, that's the id and the name.
type Nodes = HashMap<usize, Option<(usize, String)>>;

pub(super) fn nodes(expr: &Expr) -> Result<Nodes> {
    struct Collector(Nodes);

    impl PlFold for Collector {
        fn fold_expr(&mut self, mut expr: Expr) -> Result<Expr> {
            if let Some(id) = expr.id {
                let target = match (&expr.kind, expr.target_id) {
                    (ExprKind::Ident(ident), Some(target)) => Some((target, ident.name.clone())),
                    _ => None,
                };
                self.0.insert(id, target);
            }
            expr.kind = self.fold_expr_kind(expr.kind)?;
            Ok(expr)
        }
    }

    let mut collector = Collector(Nodes::new());
    collector.fold_expr(expr.clone())?;
    Ok(collector.0)
}

/// Replaces ids of the nodes of a relation, and references to them.
pub(super) struct RelationIdReplacer<'a>(pub &'a NewIds);

impl RelationIdReplacer<'_> {
    fn replace(&self, id: &mut usize) {
        *id = *self.0.get(id).unwrap_or(id);
    }
}

impl PlFold for RelationIdReplacer<'_> {
    fn fold_expr(&mut self, mut expr: Expr) -> Result<Expr> {
        expr.id.iter_mut().for_each(|id| self.replace(id));
        expr.target_id.iter_mut().for_each(|id| self.replace(id));

        if let Some(lineage) = &mut expr.lineage {
            for input in &mut lineage.inputs {
                self.replace(&mut input.id);
            }
            for column in (lineage.columns.iter_mut()).chain(&mut lineage.prev_columns) {
                match column {
                    LineageColumn::Single { target_id: id, .. }
                    | LineageColumn::All { input_id: id, .. } => self.replace(id),
                }
            }
        }

        expr.kind = self.fold_expr_kind(expr.kind)?;
        Ok(expr)
    }
}

/// Replaces references that were made via `that`, in an argument passed next to
/// the relation. The argument might have been resolved before the relation got its
/// new ids, when it's a param of a function that wraps `join`.
pub(super) struct ThatReplacer<'a>(pub &'a NewIds);

impl PlFold for ThatReplacer<'_> {
    fn fold_expr(&mut self, mut expr: Expr) -> Result<Expr> {
        if let (ExprKind::Ident(ident), Some(target)) = (&expr.kind, &mut expr.target_id) {
            if ident.starts_with_part(NS_THAT) {
                *target = *self.0.get(target).unwrap_or(target);
            }
        }
        expr.kind = self.fold_expr_kind(expr.kind)?;
        Ok(expr)
    }
}
