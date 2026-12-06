//! Relaxation of clock predicates (`now()`, `transaction_timestamp()`,
//! `statement_timestamp()`) in single-table `WHERE` clauses (ADR-075).
//!
//! When enabled by configuration (`[clock_predicates] mode = "relax"`),
//! conjunctive `WHERE` predicates that call a zero-arg clock builtin are
//! stripped from the population and CDC `UpdateQuery` form (`relaxed`), while
//! the original predicate stays in the cache-side `serve_shape` (re-evaluated
//! per hit under `ShapeGate::Recompute`).

use crate::catalog::{is_clock_predicate_function, schema_is_builtin};
#[cfg(any(feature = "proxy", test))]
use crate::query::ast::BinaryOp;
#[cfg(any(feature = "proxy", test))]
use crate::query::ast::rope::{Select, TreeBuilder};
use crate::query::ast::rope::{Body, NodeKind, NodeRef, QueryTree, Source, View, Where};
#[cfg(any(feature = "proxy", test))]
use crate::query::resolve::{BindingsBuilder, ResolvedQuery, TableSlot};

/// Upper bound on the Cartesian product of `IN`/`= ANY` sets across primary-key
/// columns when relaxing a clock predicate without a covering cached parent.
#[cfg(any(feature = "proxy", test))]
pub(crate) const MAX_RELAX_PK_COMBINATIONS: usize = 64;

/// Whether `node` is a zero-argument builtin clock function call (`now()`,
/// `transaction_timestamp()`, `statement_timestamp()`), optionally qualified by
/// `pg_catalog`, with no aggregate/window modifiers.
pub(crate) fn node_is_clock_predicate_call(node: NodeRef<'_>) -> bool {
    matches!(
        node.kind(),
        NodeKind::Function {
            schema,
            name,
            arg_count: 0,
            agg_star: false,
            agg_distinct: false,
            order_count: 0,
            has_filter: false,
            has_over: false,
        } if schema_is_builtin(schema.as_deref()) && is_clock_predicate_function(name)
    )
}

/// Whether any node inside `expr`'s subtree is a zero-arg clock builtin call.
pub(crate) fn where_subtree_has_clock_call(expr: Where<'_>) -> bool {
    expr.node_ref()
        .subtree()
        .any(node_is_clock_predicate_call)
}

/// Whether `tree` is a plain `SELECT` over a single base `Table` in `FROM`
/// with no CTEs (eligible for Phase-1 clock-predicate relaxation).
pub(crate) fn query_tree_is_single_base_table_select(tree: &QueryTree) -> bool {
    let root = tree.root();
    if root.ctes().len() > 0 {
        return false;
    }
    let Body::Select(select) = root.body() else {
        return false;
    };
    let mut from = select.from();
    matches!(
        (from.next(), from.next()),
        (Some(Source::Table(_)), None)
    )
}

/// Whether `tree` is a single-table `SELECT` whose `WHERE` clause calls a
/// clock function (used to gate in-transaction serving on the relay path).
pub(crate) fn query_tree_has_clock_where(tree: &QueryTree) -> bool {
    if !query_tree_is_single_base_table_select(tree) {
        return false;
    }
    let Body::Select(select) = tree.root().body() else {
        return false;
    };
    select
        .where_clause()
        .is_some_and(where_subtree_has_clock_call)
}

/// Drop top-level `WHERE` conjuncts containing clock function calls from a
/// single-table `SELECT`, returning `None` when nothing changes.
#[cfg(any(feature = "proxy", test))]
pub(crate) fn query_clock_predicates_relax(bound: &ResolvedQuery) -> Option<ResolvedQuery> {
    if !query_tree_is_single_base_table_select(bound.tree()) {
        return None;
    }
    let root = bound.tree().root();
    let Body::Select(select) = root.body() else {
        return None;
    };
    let where_clause = select.where_clause()?;
    let conjuncts = where_clause.conjuncts();
    let mut kept = Vec::with_capacity(conjuncts.len());
    let mut dropped_any = false;
    for conjunct in conjuncts {
        if where_subtree_has_clock_call(conjunct) {
            dropped_any = true;
        } else {
            kept.push(conjunct);
        }
    }
    if !dropped_any {
        return None;
    }

    let mut builder = TreeBuilder::over(bound.tree());
    let q_open = builder.open_from(root.node_ref().kind().clone(), root.id());
    let select_kind = select_kind_with_where(select, !kept.is_empty());
    let s_open = builder.open_from(select_kind, select.id());

    for item in select.items().into_iter().flatten() {
        builder.keep(item.id());
    }
    for source in select.from() {
        builder.keep(source.id());
    }
    if !kept.is_empty() {
        and_chain_keep(&mut builder, &kept);
    }
    for column in select.group_by() {
        builder.keep(column.id());
    }
    if let Some(having) = select.having() {
        builder.keep(having.id());
    }
    builder.close(s_open);

    for clause in root.order_by() {
        builder.keep(clause.id());
    }
    if let Some(limit) = root.limit_count() {
        builder.keep(limit.id());
    }
    if let Some(offset) = root.limit_offset() {
        builder.keep(offset.id());
    }
    builder.close(q_open);

    let (tree, remap) = builder.finish();
    let bindings = BindingsBuilder::from_remapped(bound.bindings(), &remap).finish();
    Some(ResolvedQuery::new(tree, bindings))
}

#[cfg(any(feature = "proxy", test))]
fn select_kind_with_where(select: Select<'_>, has_where: bool) -> NodeKind {
    let mut kind = select.node_ref().kind().clone();
    if let NodeKind::Select {
        has_where: flag, ..
    } = &mut kind
    {
        *flag = has_where;
    }
    kind
}

#[cfg(any(feature = "proxy", test))]
fn and_chain_keep(builder: &mut TreeBuilder<'_>, items: &[Where<'_>]) {
    let Some((last, init)) = items.split_last() else {
        return;
    };
    if init.is_empty() {
        builder.keep(last.id());
        return;
    }
    let open = builder.open(NodeKind::Binary { op: BinaryOp::And });
    and_chain_keep(builder, init);
    builder.keep(last.id());
    builder.close(open);
}

/// Whether `relaxed` (a single-base-table `SELECT`) constrains every primary-key
/// column of its table to an equality or small `IN` list (Cartesian product ≤
/// [`MAX_RELAX_PK_COMBINATIONS`]), guaranteeing bounded population rows.
#[cfg(any(feature = "proxy", test))]
pub(crate) fn resolved_query_fixes_primary_key(relaxed: &ResolvedQuery) -> bool {
    if !query_tree_is_single_base_table_select(relaxed.tree()) {
        return false;
    }
    let Body::Select(select) = relaxed.tree().root().body() else {
        return false;
    };
    let Some(Source::Table(table_ref)) = select.from().next() else {
        return false;
    };
    let Some(slot) = relaxed.bindings().source(table_ref.id()) else {
        return false;
    };
    let Some(TableSlot::Base { table, .. }) = relaxed.bindings().slot(slot) else {
        return false;
    };
    let Some(branch) = relaxed.predicates().branch(select.id()) else {
        return false;
    };
    let Some(rel_preds) = branch.relation_predicates(slot) else {
        return false;
    };
    rel_preds
        .ranges
        .pk_fixed_max_rows(&table.primary_key_columns, MAX_RELAX_PK_COMBINATIONS)
}

#[cfg(test)]
mod tests {
    use iddqd::BiHashMap;
    use postgres_types::Type;

    use super::*;
    use crate::cache::admission::{
        CandidateState, SubsumerCandidate, SubsumerSource, SubsumptionCover, SubsumptionReference,
        subsumption_covered, subsumption_references,
    };
    use crate::catalog::{
        Catalog, ColumnCollation, ColumnMetadata, ColumnPosition, TableMetadata, TypeModifier,
    };
    use crate::oid::TypeOid;
    use crate::query::ast::query_tree_parse;
    use crate::query::resolve::query_tree_resolve;

    fn kv_catalog(pk_cols: &[&str]) -> Catalog {
        let cols = [
            ("k1", TypeOid::from_raw(25), Type::TEXT, "text"),
            ("k2", TypeOid::from_raw(23), Type::INT4, "int4"),
            ("val", TypeOid::from_raw(25), Type::TEXT, "text"),
            (
                "expires_at",
                TypeOid::from_raw(1184),
                Type::TIMESTAMPTZ,
                "timestamptz",
            ),
        ];
        let store = cols.into_iter().enumerate().map(|(i, (name, oid, ty, ty_name))| {
            ColumnMetadata {
                name: name.into(),
                position: ColumnPosition::from_index(i).expect("column position"),
                type_oid: oid,
                data_type: ty,
                type_name: ty_name.into(),
                cache_type_name: ty_name.into(),
                type_modifier: TypeModifier::NONE,
                is_primary_key: pk_cols.contains(&name),
                collation: ColumnCollation::BYTES,
            }
        });
        let mut catalog = BiHashMap::new();
        catalog.insert_overwrite(TableMetadata::for_test("kv", 1001, store).into());
        catalog
    }

    fn resolve_kv(sql: &str, pk_cols: &[&str]) -> ResolvedQuery {
        let catalog = kv_catalog(pk_cols);
        let tree = query_tree_parse(sql).expect("parse");
        let bindings = query_tree_resolve(&tree, &catalog, &["public"]).expect("resolve");
        ResolvedQuery::new(tree, bindings)
    }

    #[test]
    fn test_relax_strips_only_clock_conjuncts_and_preserves_bindings() {
        let bound = resolve_kv(
            "SELECT val FROM kv WHERE k1 = 'abc' AND expires_at < now()",
            &["k1"],
        );
        let relaxed = query_clock_predicates_relax(&bound).expect("relaxed");
        assert_eq!(relaxed.sql(), "SELECT public.kv.val FROM public.kv WHERE public.kv.k1 = 'abc'");
        assert!(resolved_query_fixes_primary_key(&relaxed));

        let no_where = resolve_kv(
            "SELECT val FROM kv WHERE expires_at < now()",
            &["k1"],
        );
        let relaxed_all = query_clock_predicates_relax(&no_where).expect("relaxed");
        assert_eq!(relaxed_all.sql(), "SELECT public.kv.val FROM public.kv");
        assert!(!resolved_query_fixes_primary_key(&relaxed_all));
    }

    #[test]
    fn test_pk_fixed_bounds_and_composite_keys() {
        // Composite PK: fixing only one column is unbounded.
        let one_of_two = resolve_kv(
            "SELECT val FROM kv WHERE k1 = 'abc' AND expires_at < now()",
            &["k1", "k2"],
        );
        let relaxed_one = query_clock_predicates_relax(&one_of_two).expect("relaxed");
        assert!(!resolved_query_fixes_primary_key(&relaxed_one));

        // Fixing both PK columns is bounded.
        let both = resolve_kv(
            "SELECT val FROM kv WHERE k1 = 'abc' AND k2 = 42 AND expires_at < now()",
            &["k1", "k2"],
        );
        let relaxed_both = query_clock_predicates_relax(&both).expect("relaxed");
        assert!(resolved_query_fixes_primary_key(&relaxed_both));

        // Contradiction (Empty) is trivially bounded (0 rows).
        let empty = resolve_kv(
            "SELECT val FROM kv WHERE k1 = 'a' AND k1 = 'b' AND expires_at < now()",
            &["k1"],
        );
        let relaxed_empty = query_clock_predicates_relax(&empty).expect("relaxed");
        assert!(resolved_query_fixes_primary_key(&relaxed_empty));

        // Range on PK is unbounded.
        let range = resolve_kv(
            "SELECT val FROM kv WHERE k2 > 10 AND expires_at < now()",
            &["k2"],
        );
        let relaxed_range = query_clock_predicates_relax(&range).expect("relaxed");
        assert!(!resolved_query_fixes_primary_key(&relaxed_range));

        // IN list within MAX_RELAX_PK_COMBINATIONS vs exceeding it.
        let small_in: Vec<String> = (0..10).map(|i| format!("'{i}'")).collect();
        let small_sql = format!(
            "SELECT val FROM kv WHERE k1 IN ({}) AND expires_at < now()",
            small_in.join(", ")
        );
        let relaxed_small =
            query_clock_predicates_relax(&resolve_kv(&small_sql, &["k1"])).expect("relaxed");
        assert!(resolved_query_fixes_primary_key(&relaxed_small));

        let large_in: Vec<String> = (0..65).map(|i| format!("'{i}'")).collect();
        let large_sql = format!(
            "SELECT val FROM kv WHERE k1 IN ({}) AND expires_at < now()",
            large_in.join(", ")
        );
        let relaxed_large =
            query_clock_predicates_relax(&resolve_kv(&large_sql, &["k1"])).expect("relaxed");
        assert!(!resolved_query_fixes_primary_key(&relaxed_large));
    }

    struct SingleParent<'a> {
        region: &'a crate::query::predicates::RelationPredicates,
    }

    impl SubsumerSource for SingleParent<'_> {
        fn candidates(
            &self,
            _reference: &SubsumptionReference,
        ) -> impl Iterator<Item = SubsumerCandidate<'_>> {
            std::iter::once(SubsumerCandidate {
                fingerprint: crate::query::Fingerprint::from_raw(99),
                region: &self.region.ranges,
                has_limit: false,
                state: CandidateState::Ready,
            })
        }

        fn join_candidates(
            &self,
            _join: &crate::query::join_region::JoinRegion,
        ) -> impl Iterator<Item = SubsumerCandidate<'_>> {
            std::iter::empty()
        }
    }

    #[test]
    fn test_pinned_full_table_subsumes_relaxed_clock_query() {
        let pinned = resolve_kv("SELECT * FROM kv", &["k1"]);
        let pinned_region = pinned
            .predicates()
            .branches()
            .first()
            .and_then(|b| {
                let crate::query::ast::rope::Body::Select(select) = pinned.tree().root().body()
                else {
                    return None;
                };
                let crate::query::ast::rope::Source::Table(t) = select.from().next()? else {
                    return None;
                };
                let s = pinned.bindings().source(t.id())?;
                b.predicates.relation_predicates(s)
            })
            .expect("pinned relation predicates");

        // Even without a PK filter, relaxed `SELECT val FROM kv WHERE expires_at < now()`
        // is subsumed by pinned `SELECT * FROM kv`.
        let scan_clock = resolve_kv("SELECT val FROM kv WHERE expires_at < now()", &["k1"]);
        let relaxed = query_clock_predicates_relax(&scan_clock).expect("relaxed");
        let refs = subsumption_references(&relaxed).expect("refs");
        let cover = subsumption_covered(
            &refs,
            relaxed.predicates().join_region(),
            &SingleParent {
                region: pinned_region,
            },
        );
        assert_eq!(cover, Some(SubsumptionCover::Whole));
    }
}
