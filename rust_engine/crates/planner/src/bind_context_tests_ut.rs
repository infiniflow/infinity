use super::*;

fn cte(alias: &str, masked: &[&str]) -> CommonTableExpressionInfo {
    let statement = parser::parse("SELECT id FROM t")
        .expect("the CTE body parses")
        .remove(0);
    CommonTableExpressionInfo::new(
        alias.to_string(),
        Box::new(statement),
        masked.iter().map(|m| m.to_string()).collect(),
    )
}

fn table_context(table: &str, index: usize, columns: &[&str]) -> BindContext {
    let mut context = BindContext::make(None);
    context.add_table_binding(
        table,
        index,
        columns.iter().map(|c| c.to_string()).collect(),
    );
    context
}

/// `GetNewLogicalNodeId` / `GenerateBindingContextIndex` /
/// `GenerateTableIndex` hand out one sequence: a child and its parent never
/// see the same index twice.
#[test]
fn index_generators_delegate_to_the_root() {
    let root = Rc::new(BindContext::make(None));
    let child = BindContext::make(Some(root.clone()));
    assert_eq!(root.generate_table_index(), 1);
    assert_eq!(child.generate_table_index(), 2);
    assert_eq!(root.generate_table_index(), 3);
    assert_eq!(child.knn_table_index.get(), 2);

    assert_eq!(root.get_new_logical_node_id(), 1);
    assert_eq!(child.get_new_logical_node_id(), 2);

    let first = child.binding_context_id;
    let second = BindContext::make(Some(root.clone())).binding_context_id;
    assert_eq!(root.binding_context_id, 1);
    assert_eq!(first, 2);
    assert_eq!(second, 3);
}

/// An unqualified name binds through the one binding that produces it; the
/// same name in two bindings is ambiguous.
#[test]
fn unqualified_column_resolves_or_is_ambiguous() {
    let mut context = table_context("t1", 1, &["id", "name"]);
    assert_eq!(
        context
            .resolve_column_id(&ColumnIdentifier::parse("name"), 0)
            .unwrap(),
        Some(ResolvedColumn {
            table_name: "t1".to_string(),
            table_index: 1,
            column_name: "name".to_string(),
            column_index: 1,
            depth: 0,
        })
    );

    // `AddBinding` records the producer of every column name.
    assert_eq!(
        context.binding_names_by_column.get("id"),
        Some(&vec!["t1".to_string()])
    );

    context.add_table_binding("t2", 2, vec!["id".to_string()]);
    let err = context
        .resolve_column_id(&ColumnIdentifier::parse("id"), 0)
        .unwrap_err();
    assert_eq!(
        err.to_string(),
        "invalid argument: Ambiguous column table_name: id"
    );
    // Qualifying the name disambiguates it.
    assert_eq!(
        context
            .resolve_column_id(&ColumnIdentifier::parse("t2.id"), 0)
            .unwrap()
            .unwrap()
            .binding(),
        ColumnBinding::new(2, 0)
    );
}

/// A qualified name binds to that binding's `(table_index, column_index)`.
#[test]
fn qualified_column_binds_to_its_binding() {
    let mut context = table_context("t1", 3, &["id", "name"]);
    context.add_table_binding("t2", 4, vec!["id".to_string(), "name".to_string()]);
    let resolved = context
        .resolve_column_id(&ColumnIdentifier::parse("t2.name"), 0)
        .unwrap()
        .unwrap();
    assert_eq!(
        (resolved.table_index, resolved.column_index),
        (4, 1),
        "{resolved:?}"
    );
    assert_eq!(resolved.binding(), ColumnBinding::new(4, 1));
    // A database/schema-qualified reference names the same table.
    assert_eq!(
        context
            .resolve_column_id(&ColumnIdentifier::parse("db.t1.id"), 0)
            .unwrap()
            .unwrap()
            .binding(),
        ColumnBinding::new(3, 0)
    );
}

/// Unknown columns and unknown tables carry the reference's message.
#[test]
fn unknown_column_and_table_use_the_reference_message() {
    let context = table_context("t1", 1, &["id"]);
    // Nothing produces the name here, so the reference returns `nullptr`
    // for the enclosing scope (or for the planner) to report.
    assert_eq!(
        context
            .resolve_column_id(&ColumnIdentifier::parse("nope"), 0)
            .unwrap(),
        None
    );
    // A known table without that column is an error, not "not bound": the
    // reference raises it from inside the binding.
    assert_eq!(
        context
            .resolve_column_id(&ColumnIdentifier::parse("t1.nope"), 0)
            .unwrap_err()
            .to_string(),
        "invalid argument: t1.nope doesn't exist."
    );
    // An unknown qualifier is "not bound here", for the parent to answer.
    assert_eq!(
        context
            .resolve_column_id(&ColumnIdentifier::parse("t9.id"), 0)
            .unwrap(),
        None
    );
}

/// `ResolveColumnId` walks to the parent and reports the depth it bound at.
#[test]
fn resolution_walks_to_the_parent() {
    let root = Rc::new(table_context("t1", 1, &["id"]));
    let child = BindContext::make(Some(root));
    let resolved = child
        .resolve_column_id(&ColumnIdentifier::parse("id"), 0)
        .unwrap()
        .unwrap();
    assert_eq!(resolved.table_index, 1);
    assert_eq!(resolved.depth, 1);
}

/// `AddBindContext` merges the tables, both index maps and the bindings,
/// appends the column producers, and rejects a duplicate table name.
#[test]
fn add_bind_context_merges_and_rejects_duplicates() {
    let mut merged = table_context("t1", 1, &["id", "k"]);
    let mut other = BindContext::make(None);
    other.generate_table_index(); // consumes index 1 of its own root
    other.add_table_binding("t2", 2, vec!["k".to_string()]);
    merged.add_bind_context(&other).unwrap();

    assert_eq!(merged.table_names, vec!["t1".to_string(), "t2".to_string()]);
    assert_eq!(merged.table_name2table_index.get("t2"), Some(&2));
    assert_eq!(
        merged.table_table_index2table_name.get(&2),
        Some(&"t2".to_string())
    );
    assert!(merged.binding_by_name.contains_key("t2"));
    // Appended, not replaced.
    assert_eq!(
        merged.binding_names_by_column.get("k"),
        Some(&vec!["t1".to_string(), "t2".to_string()])
    );
    assert_eq!(
        merged.flat_offsets(),
        [(1, 0), (2, 2)].into_iter().collect::<HashMap<_, _>>()
    );

    let mut duplicate = BindContext::make(None);
    duplicate.add_table_binding("t1", 9, vec!["id".to_string()]);
    let err = merged.add_bind_context(&duplicate).unwrap_err();
    // `UnrecoverableError` in C++: the bare message, code 1.
    assert_eq!(err.to_string(), "t1 was bound before");
    assert_eq!(err.status_code(), 1);

    // A distinct name reusing a bound table index.
    let mut duplicate_index = BindContext::make(None);
    duplicate_index.add_table_binding("t3", 1, vec!["id".to_string()]);
    assert_eq!(
        merged
            .add_bind_context(&duplicate_index)
            .unwrap_err()
            .to_string(),
        "Table index: 1 is bound before"
    );

    // A distinct table name reusing a bound binding name: a view registers a
    // binding without a table entry, so only `binding_by_name` collides.
    let mut duplicate_binding = BindContext::make(None);
    duplicate_binding.add_view_binding("t1", 50, vec!["id".to_string()]);
    assert_eq!(
        merged
            .add_bind_context(&duplicate_binding)
            .unwrap_err()
            .to_string(),
        "Table: t1 was bound before"
    );
}

/// `GetCTE` returns a CTE only when this scope's `masked_name_set` names it,
/// and otherwise asks the parent.
#[test]
fn get_cte_respects_the_masked_name_set() {
    let root = Rc::new({
        let mut root = BindContext::make(None);
        root.cte_map
            .insert("visible".to_string(), Rc::new(cte("visible", &["visible"])));
        root.cte_map
            .insert("masked".to_string(), Rc::new(cte("masked", &[])));
        root
    });
    assert_eq!(
        root.get_cte("visible").map(|c| c.alias.clone()),
        Some("visible".to_string())
    );
    // Declared here but masked by a nearer scope: invisible.
    assert!(root.get_cte("masked").is_none());

    let child = BindContext::make(Some(root));
    assert_eq!(
        child.get_cte("visible").map(|c| c.alias.clone()),
        Some("visible".to_string())
    );
    assert!(child.get_cte("absent").is_none());
}

/// The CTE/view/table bound sets are visible from a child scope.
#[test]
fn bound_sets_are_visible_from_a_child() {
    let mut root = BindContext::make(None);
    let info = cte("c", &["c"]);
    root.bound_cte(&info);
    root.bound_view("v");
    root.bound_table("t");
    let child = BindContext::make(Some(Rc::new(root.clone())));
    assert!(child.is_cte_bound(&info));
    assert!(child.is_view_bound("v"));
    assert!(child.is_table_bound("t"));
    assert!(!child.is_table_bound("other"));
}

/// `AddViewBinding` only registers a binding (no table entry), exactly as
/// `bind_context_impl.cpp:165` does.
#[test]
fn add_view_binding_registers_no_table() {
    let mut context = BindContext::make(None);
    context.add_view_binding("v", 7, vec!["a".to_string()]);
    assert!(context.binding_by_name.contains_key("v"));
    assert!(context.table_names.is_empty());
    assert!(context.table_name2table_index.is_empty());
    assert_eq!(context.binding_by_name["v"].binding_type, BindingType::View);
}

/// `BoundSearch`: fusion scores; the first KNN distance type picks
/// distance vs similarity; a conflicting type clears both.
#[test]
fn bound_search_decides_the_allowed_pseudo_columns() {
    let mut context = BindContext::make(None);
    context
        .bound_search(Some(&SearchExpr::new(
            vec![MatchExpr::Knn(KnnDistanceType::L2)],
            false,
        )))
        .unwrap();
    assert!(context.allow_distance);
    assert!(!context.allow_similarity);
    assert!(!context.allow_score);

    let mut context = BindContext::make(None);
    context
        .bound_search(Some(&SearchExpr::new(
            vec![MatchExpr::Knn(KnnDistanceType::Cosine)],
            false,
        )))
        .unwrap();
    assert!(context.allow_similarity);

    // The same distance type twice is not a conflict.
    let mut context = BindContext::make(None);
    context
        .bound_search(Some(&SearchExpr::new(
            vec![
                MatchExpr::Knn(KnnDistanceType::InnerProduct),
                MatchExpr::Knn(KnnDistanceType::InnerProduct),
            ],
            false,
        )))
        .unwrap();
    assert!(context.allow_similarity);

    // Different types clear both.
    let mut context = BindContext::make(None);
    context
        .bound_search(Some(&SearchExpr::new(
            vec![
                MatchExpr::Knn(KnnDistanceType::L2),
                MatchExpr::Knn(KnnDistanceType::Cosine),
            ],
            false,
        )))
        .unwrap();
    assert!(!context.allow_distance);
    assert!(!context.allow_similarity);

    // A full-text MATCH scores.
    let mut context = BindContext::make(None);
    context
        .bound_search(Some(&SearchExpr::new(vec![MatchExpr::Match], false)))
        .unwrap();
    assert!(context.allow_score);

    // Fusion wins outright.
    let mut context = BindContext::make(None);
    context
        .bound_search(Some(&SearchExpr::new(
            vec![MatchExpr::Knn(KnnDistanceType::L2)],
            true,
        )))
        .unwrap();
    assert!(context.allow_score);
    assert!(!context.allow_distance);

    // `nullptr` changes nothing.
    let mut context = BindContext::make(None);
    context.bound_search(None).unwrap();
    assert!(!context.allow_score);
}

/// `AddCorrelatedColumnExpr` records the column in the current context *and*
/// in every enclosing one, and dedupes by binding.
#[test]
fn correlated_columns_are_recorded_in_the_parent_chain() {
    let root = Rc::new(BindContext::make(None));
    let child = BindContext::make(Some(root.clone()));
    let column = ResolvedColumn {
        table_name: "t".to_string(),
        table_index: 1,
        column_name: "id".to_string(),
        column_index: 0,
        depth: 1,
    };
    child.add_correlated_column_expr(&column);
    child.add_correlated_column_expr(&column);
    assert!(child.has_correlated_column());
    assert!(root.has_correlated_column());
    assert_eq!(child.correlated_column_exprs.borrow().len(), 1);
    assert_eq!(
        child
            .correlated_column_map
            .borrow()
            .get(&ColumnBinding::new(1, 0)),
        Some(&0)
    );
}
