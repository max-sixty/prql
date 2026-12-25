use std::collections::HashMap;

use crate::ir::pl::{
    fold_column_sorts, fold_transform_kind, ColumnSort, Expr, ExprKind, PlFold, TransformCall,
    TransformKind, WindowFrame,
};
use crate::Result;

/// Flattens group and window [TransformCall]s into a single pipeline.
/// Sets partition, window and sort of [TransformCall].
#[derive(Default, Debug)]
pub struct Flattener {
    /// Sort affects downstream transforms in a pipeline.
    /// Because transform pipelines are represented by nested [TransformCall]s,
    /// affected transforms are all ancestor nodes of sort [TransformCall].
    /// This means that this field has to be set after folding inner table,
    /// so it's passed to parent call of `fold_transform_call`
    sort: Vec<ColumnSort>,

    sort_undone: bool,

    /// Group affects transforms in it's inner pipeline.
    /// This means that this field has to be set before folding inner pipeline,
    /// and unset after the folding.
    partition: Option<Box<Expr>>,

    /// Window affects transforms in it's inner pipeline.
    /// This means that this field has to be set before folding inner pipeline,
    /// and restored to the enclosing frame after the folding.
    window: WindowFrame,

    /// Window and group contain Closures in their inner pipelines.
    /// These closures have form similar to this function:
    /// ```prql
    /// let closure = tbl_chunk -> (derive ... (sort ... (tbl_chunk)))
    /// ```
    /// To flatten a window or group, we need to replace group/window transform
    /// with their closure's body and replace `tbl_chunk` with pipeline
    /// preceding the group/window transform.
    ///
    /// That's what `replace_map` is for.
    replace_map: HashMap<usize, Expr>,
}

impl Flattener {
    pub fn fold(expr: Expr) -> Expr {
        let mut f = Flattener::default();
        f.fold_expr(expr).unwrap()
    }

    /// Returns whether a flattened window body contains a sort, and whether it
    /// contains a group or an aggregate, which reset the order. `input_id` is the
    /// id of the window's input, where the body starts.
    fn inspect_window_body(&self, mut body: &Expr, input_id: Option<usize>) -> (bool, bool) {
        let (mut has_sort, mut resets_order) = (false, false);
        while body.id != input_id {
            let ExprKind::TransformCall(call) = &body.kind else {
                break;
            };
            has_sort |= matches!(*call.kind, TransformKind::Sort { .. });
            // Within an outer group, every transform has that group's partition.
            resets_order |= matches!(*call.kind, TransformKind::Aggregate { .. })
                || (self.partition.is_none()
                    && call
                        .partition
                        .as_ref()
                        .is_some_and(|by| !is_empty_tuple(by)));
            body = &call.input;
        }
        (has_sort, resets_order)
    }
}

fn is_empty_tuple(expr: &Expr) -> bool {
    matches!(expr.kind, ExprKind::Tuple(ref fields) if fields.is_empty())
}

impl PlFold for Flattener {
    fn fold_expr(&mut self, mut expr: Expr) -> Result<Expr> {
        if let Some(target) = &expr.target_id {
            if let Some(replacement) = self.replace_map.remove(target) {
                return Ok(replacement);
            }
        }

        expr.kind = match expr.kind {
            ExprKind::TransformCall(t) => {
                log::debug!("flattening {}", (*t.kind).as_ref());

                let (input, kind) = match *t.kind {
                    TransformKind::Sort { by } => {
                        // fold
                        let by = fold_column_sorts(self, by)?;
                        let input = self.fold_expr(*t.input)?;

                        self.sort.clone_from(&by);

                        if self.sort_undone {
                            return Ok(input);
                        } else {
                            (input, TransformKind::Sort { by })
                        }
                    }
                    TransformKind::Group { by, pipeline } => {
                        let sort_undone = self.sort_undone;
                        // Only reset the order if there's an actual partition. An
                        // empty group {} keeps the order (#5100), both for the final
                        // query and for window functions inside and after it.
                        let keeps_order = is_empty_tuple(&by);
                        if !keeps_order {
                            self.sort_undone = true;
                        }

                        let input = self.fold_expr(*t.input)?;
                        let input_id = input.id;

                        let pipeline = pipeline.kind.into_func().unwrap();

                        let table_param = &pipeline.params[0];
                        let param_id = table_param.name.parse::<usize>().unwrap();

                        self.replace_map.insert(param_id, input);
                        self.partition = Some(by);
                        if !keeps_order {
                            self.sort.clear();
                        }

                        let pipeline = self.fold_expr(*pipeline.body)?;

                        self.replace_map.remove(&param_id);
                        let by = self.partition.take();
                        if !keeps_order {
                            self.sort.clear();
                        }
                        self.sort_undone = sort_undone;

                        if pipeline.id != input_id {
                            return Ok(Expr {
                                ty: expr.ty,
                                lineage: expr.lineage,
                                ..pipeline
                            });
                        }

                        // No transform of the group's pipeline survived (e.g. a lone sort
                        // was dropped), so the body folded back to the group's input and
                        // nothing carries the partition. The `by` columns would then never
                        // be lowered, yet the group's lineage — and every later transform —
                        // references them. Keep them declared with an empty derive that
                        // carries the partition.
                        expr.kind = ExprKind::TransformCall(TransformCall {
                            input: Box::new(pipeline),
                            kind: Box::new(TransformKind::Derive {
                                assigns: Box::new(Expr::new(ExprKind::Tuple(vec![]))),
                            }),
                            partition: by,
                            frame: self.window.clone(),
                            sort: vec![],
                        });
                        return Ok(expr);
                    }
                    TransformKind::Window {
                        kind,
                        range,
                        pipeline,
                    } => {
                        let tbl = self.fold_expr(*t.input)?;
                        let tbl_id = tbl.id;
                        let prev_sort = self.sort.clone();
                        let pipeline = pipeline.kind.into_func().unwrap();

                        let table_param = &pipeline.params[0];
                        let param_id = table_param.name.parse::<usize>().unwrap();

                        self.replace_map.insert(param_id, tbl);
                        // Restore the enclosing frame afterwards, so a nested
                        // `window` doesn't reset the outer one.
                        let prev_window =
                            std::mem::replace(&mut self.window, WindowFrame { kind, range });

                        let pipeline = self.fold_expr(*pipeline.body)?;

                        self.window = prev_window;
                        self.replace_map.remove(&param_id);

                        // A sort in the body is local to the window, so the order from
                        // before the window returns after it (#3619), unless a group or
                        // an aggregate in the body reset that order.
                        let (has_sort, resets_order) = self.inspect_window_body(&pipeline, tbl_id);
                        self.sort = if resets_order { vec![] } else { prev_sort };

                        if has_sort {
                            // The body's sort is still in the pipeline, where a `take` in
                            // the body needs it. Sort again to end its effect. An empty
                            // sort means no order.
                            expr.kind = ExprKind::TransformCall(TransformCall {
                                input: Box::new(pipeline),
                                kind: Box::new(TransformKind::Sort {
                                    by: self.sort.clone(),
                                }),
                                partition: None,
                                frame: WindowFrame::default(),
                                sort: vec![],
                            });
                            return Ok(expr);
                        }

                        return Ok(Expr {
                            ty: expr.ty,
                            lineage: expr.lineage,
                            ..pipeline
                        });
                    }
                    kind => {
                        let input = self.fold_expr(*t.input)?;

                        // For join/append, folding the `with` sub-pipeline (which happens
                        // inside `fold_transform_kind`) may set `self.sort` to the sub-pipeline's
                        // sort. That sort references columns of the joined relation, which are not
                        // in scope for downstream transforms in the outer pipeline. Per the PRQL
                        // spec a join retains the left (input) side's order, so snapshot the
                        // input's sort and restore it after folding the kind.
                        let input_sort =
                            matches!(kind, TransformKind::Join { .. } | TransformKind::Append(_))
                                .then(|| self.sort.clone());

                        let kind = fold_transform_kind(self, kind)?;

                        if let Some(input_sort) = input_sort {
                            self.sort = input_sort;
                        }

                        (input, kind)
                    }
                };

                // In case we're appending or joining another pipeline, we do not want to apply the
                // sub-pipeline's sort, as it may result in column lookup errors. Without this, we
                // would try to join on `album_id` in the outer pipeline of the following query, but
                // the column does not exist
                //
                // from artists
                // join side:left (
                //   from albums
                //   sort {`album_id`}
                //   derive {`album_name` = `name`}
                //   select {`artist_id`, `album_name`}
                // ) (this.id == that.artist_id)
                let sort = if matches!(kind, TransformKind::Join { .. } | TransformKind::Append(_))
                {
                    vec![]
                } else {
                    self.sort.clone()
                };

                // An aggregate leaves one row per partition, so the earlier order
                // doesn't carry past it; its sort columns may not even exist anymore.
                if matches!(kind, TransformKind::Aggregate { .. }) {
                    self.sort.clear();
                }

                ExprKind::TransformCall(TransformCall {
                    input: Box::new(input),
                    kind: Box::new(kind),
                    partition: self.partition.clone(),
                    frame: self.window.clone(),
                    sort,
                })
            }
            kind => self.fold_expr_kind(kind)?,
        };
        Ok(expr)
    }
}

#[cfg(test)]
mod tests {
    use insta::assert_snapshot;

    #[test]
    fn test_nested_window_restores_outer_frame() {
        // `c` is computed after the inner `window` closes, so it should use the
        // outer `rows:0..1` frame rather than an unbounded one.
        let query = r#"
        from t
        window rows:0..1 (
          window rows:-3..0 (derive {a = sum b})
          derive {c = sum d}
        )
        "#;
        assert_snapshot!(crate::tests::compile(query).unwrap(), @"
        SELECT
          *,
          SUM(b) OVER (ROWS BETWEEN 3 PRECEDING AND CURRENT ROW) AS a,
          SUM(d) OVER (
            ROWS BETWEEN CURRENT ROW
            AND 1 FOLLOWING
          ) AS c
        FROM
          t
        ");
    }

    #[test]
    fn test_empty_group_keeps_sort_for_windows() {
        // `group {}` keeps the earlier order, so window functions inside and
        // after it are ordered by `x`, matching the final `ORDER BY` (#6588).
        let query = r#"
        from t
        sort x
        group {} (derive {q = row_number this})
        derive {r = row_number this}
        "#;
        assert_snapshot!(crate::tests::compile(query).unwrap(), @"
        SELECT
          *,
          ROW_NUMBER() OVER (
            ORDER BY
              x) AS q,
          ROW_NUMBER() OVER (
            ORDER BY
              x) AS r
        FROM
          t
        ORDER BY
          x
        ");

        // A sort inside `group {}` carries on after it.
        let query = r#"
        from t
        group {} (sort y)
        derive {r = row_number this}
        "#;
        assert_snapshot!(crate::tests::compile(query).unwrap(), @"
        SELECT
          *,
          ROW_NUMBER() OVER (
            ORDER BY
              y) AS r
        FROM
          t
        ORDER BY
          y
        ");

        // A non-empty partition still resets the order.
        let query = r#"
        from t
        sort x
        group {a} (derive {q = row_number this})
        derive {r = row_number this}
        "#;
        assert_snapshot!(crate::tests::compile(query).unwrap(), @"
        SELECT
          *,
          ROW_NUMBER() OVER (
            PARTITION BY
              a) AS q,
          ROW_NUMBER() OVER () AS r
        FROM
          t
        ");
    }

    #[test]
    fn test_aggregate_drops_sort_for_windows() {
        // The aggregate removes `x`, so later window functions can't order by it.
        let query = r#"
        from t
        sort x
        group {} (aggregate {c = count this})
        derive {r = row_number this}
        "#;
        assert_snapshot!(crate::tests::compile(query).unwrap(), @"
        WITH
        table_0 AS (
          SELECT
            COUNT(*) AS c
          FROM
            t
        )
        SELECT
          c,
          ROW_NUMBER() OVER () AS r
        FROM
          table_0
        ");

        let query = r#"
        from t
        sort x
        aggregate {c = count this}
        derive {r = row_number this}
        "#;
        assert_snapshot!(crate::tests::compile(query).unwrap(), @"
        WITH
        table_0 AS (
          SELECT
            COUNT(*) AS c
          FROM
            t
        )
        SELECT
          c,
          ROW_NUMBER() OVER () AS r
        FROM
          table_0
        ");
    }

    #[test]
    fn test_window_sort_is_local() {
        // After the window, the outer order returns for later window functions,
        // `take` and the final `ORDER BY` (#3619).
        let query = r#"
        from t
        sort x
        window rolling:3 (sort y | derive {s = average z})
        derive {r = row_number this}
        take 2
        "#;
        assert_snapshot!(crate::tests::compile(query).unwrap(), @"
        SELECT
          *,
          AVG(z) OVER (
            ORDER BY
              y ROWS BETWEEN 2 PRECEDING AND CURRENT ROW
          ) AS s,
          ROW_NUMBER() OVER (
            ORDER BY
              x) AS r
        FROM
          t
        ORDER BY
          x
        LIMIT
          2
        ");

        // Without an outer order, none remains.
        let query = r#"
        from t
        window rolling:3 (sort y | derive {s = average z})
        take 2
        "#;
        assert_snapshot!(crate::tests::compile(query).unwrap(), @"
        SELECT
          *,
          AVG(z) OVER (
            ORDER BY
              y ROWS BETWEEN 2 PRECEDING AND CURRENT ROW
          ) AS s
        FROM
          t
        LIMIT
          2
        ");

        // The same applies within a partition.
        let query = r#"
        from t
        group a (
          sort x
          window rolling:3 (sort y | derive {s = average z})
          derive {r = row_number this}
        )
        "#;
        assert_snapshot!(crate::tests::compile(query).unwrap(), @"
        SELECT
          *,
          AVG(z) OVER (
            PARTITION BY
              a
            ORDER BY
              y ROWS BETWEEN 2 PRECEDING AND CURRENT ROW
          ) AS s,
          ROW_NUMBER() OVER (
            PARTITION BY
              a
            ORDER BY
              x
          ) AS r
        FROM
          t
        ");
    }

    #[test]
    fn test_window_sort_applies_to_inner_take() {
        // The `take` picks rows by the inner sort; the outer order then returns.
        let query = r#"
        from t
        sort x
        window (sort y | take 2)
        "#;
        assert_snapshot!(crate::tests::compile(query).unwrap(), @"
        WITH
        table_0 AS (
          SELECT
            *
          FROM
            t
          ORDER BY
            y
          LIMIT
            2
        )
        SELECT
          *
        FROM
          table_0
        ORDER BY
          x
        ");
    }

    #[test]
    fn test_window_does_not_restore_reset_order() {
        // The aggregate removes `x`, so the window can't return to that order.
        let query = r#"
        from t
        sort x
        window (
          group a (aggregate {c = count this})
          sort c
          derive {q = row_number this}
        )
        derive {r = row_number this}
        "#;
        assert_snapshot!(crate::tests::compile(query).unwrap(), @"
        WITH
        table_0 AS (
          SELECT
            a,
            COUNT(*) AS c
          FROM
            t
          GROUP BY
            a
        )
        SELECT
          a,
          c,
          ROW_NUMBER() OVER (
            ORDER BY
              c) AS q,
          ROW_NUMBER() OVER () AS r
        FROM
          table_0
        ");

        // A group resets the order, but an empty one keeps it.
        let query = r#"
        from t
        sort x
        window (
          group a (derive {c = count this})
          sort y
          derive {q = row_number this}
        )
        derive {r = row_number this}
        "#;
        assert_snapshot!(crate::tests::compile(query).unwrap(), @"
        SELECT
          *,
          COUNT(*) OVER (
            PARTITION BY
              a) AS c,
          ROW_NUMBER() OVER (
            ORDER BY
              y) AS q,
          ROW_NUMBER() OVER () AS r
        FROM
          t
        ");

        let query = r#"
        from t
        sort x
        window (group {} (sort y | derive {q = row_number this}))
        derive {r = row_number this}
        "#;
        assert_snapshot!(crate::tests::compile(query).unwrap(), @"
        SELECT
          *,
          ROW_NUMBER() OVER (
            ORDER BY
              y) AS q,
          ROW_NUMBER() OVER (
            ORDER BY
              x) AS r
        FROM
          t
        ORDER BY
          x
        ");
    }
}
