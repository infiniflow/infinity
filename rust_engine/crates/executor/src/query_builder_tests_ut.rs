use super::*;
use std::collections::HashMap;

const DOC_ID_MAX_N: u32 = 100_000;
const TEST_AND_VEC_N: u32 = 70_000;
const TEST_OR_VEC_N: u32 = 10_000;
const TEST_NOT_VEC_N: u32 = 5_000;

/// Deterministic `mt19937` stand-in. The reference seeds from
/// `random_device`; a fixed seed keeps this port reproducible.
struct Rng(u64);

impl Rng {
    fn new(seed: u64) -> Self {
        Self(seed)
    }

    fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    /// `uniform_int_distribution<u32>(0, max)`, inclusive.
    fn uniform_inclusive(&mut self, max: u32) -> u32 {
        (self.next_u64() % (u64::from(max) + 1)) as u32
    }
}

fn random_doc_ids(rng: &mut Rng, max_len: u32) -> Vec<u64> {
    let size = rng.uniform_inclusive(max_len);
    let mut doc_ids: Vec<u64> = (0..size)
        .map(|_| u64::from(rng.uniform_inclusive(DOC_ID_MAX_N)))
        .collect();
    doc_ids.sort_unstable();
    doc_ids.dedup();
    doc_ids
}

fn intersect(left: &[u64], right: &[u64]) -> Vec<u64> {
    left.iter()
        .copied()
        .filter(|id| right.binary_search(id).is_ok())
        .collect()
}

fn union(left: &[u64], right: &[u64]) -> Vec<u64> {
    let mut out = Vec::with_capacity(left.len() + right.len());
    out.extend_from_slice(left);
    out.extend_from_slice(right);
    out.sort_unstable();
    out.dedup();
    out
}

fn difference(left: &[u64], right: &[u64]) -> Vec<u64> {
    left.iter()
        .copied()
        .filter(|id| right.binary_search(id).is_err())
        .collect()
}

fn term_node(term: &str) -> QueryNode {
    QueryNode::Term(TermQueryNode {
        column: "body".to_string(),
        term: term.to_string(),
        boost: 1.0,
    })
}

struct MockVectorDocIterator {
    doc_ids: Vec<u64>,
    index: usize,
    doc_id: u64,
}

impl MockVectorDocIterator {
    fn new(doc_ids: Vec<u64>) -> Self {
        Self {
            doc_ids,
            index: 0,
            doc_id: INVALID_DOC_ID,
        }
    }
}

impl DocIterator for MockVectorDocIterator {
    fn next(&mut self, doc_id: u64) -> bool {
        while self.index < self.doc_ids.len() && self.doc_ids[self.index] < doc_id {
            self.index += 1;
        }
        if self.index < self.doc_ids.len() {
            self.doc_id = self.doc_ids[self.index];
            true
        } else {
            self.doc_id = INVALID_DOC_ID;
            false
        }
    }

    fn doc_id(&self) -> u64 {
        self.doc_id
    }

    fn iterator_type(&self) -> DocIteratorType {
        DocIteratorType::TermDocIterator
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

#[derive(Default)]
struct MockTermLookup {
    docs: HashMap<(String, String), Vec<u64>>,
}

impl MockTermLookup {
    fn insert(&mut self, column: &str, term: &str, doc_ids: Vec<u64>) {
        self.docs
            .insert((column.to_string(), term.to_string()), doc_ids);
    }
}

impl TermLookup for MockTermLookup {
    fn lookup(&self, column: &str, term: &str, _boost: f64) -> Option<Box<dyn DocIterator>> {
        let doc_ids = self
            .docs
            .get(&(column.to_string(), term.to_string()))?
            .clone();
        Some(Box::new(MockVectorDocIterator::new(doc_ids)))
    }
}

fn assert_same_docs(
    actual: &mut dyn DocIterator,
    expected: &mut dyn DocIterator,
    break_on_end: bool,
) {
    for doc_id in 0..=u64::from(DOC_ID_MAX_N) + 1_000 {
        let actual_ok = actual.next(doc_id);
        let expected_ok = expected.next(doc_id);
        assert_eq!(actual_ok, expected_ok, "Next({doc_id})");
        assert_eq!(
            actual.doc_id(),
            expected.doc_id(),
            "DocID after Next({doc_id})"
        );
        if break_on_end && (!actual_ok || !expected_ok) {
            break;
        }
    }
}

#[test]
fn test_and() {
    let mut rng = Rng::new(0x5EED_0001);
    let vec_a = random_doc_ids(&mut rng, TEST_AND_VEC_N);
    let vec_b = random_doc_ids(&mut rng, TEST_AND_VEC_N);
    let vec_ab_and = intersect(&vec_a, &vec_b);
    let vec_c = random_doc_ids(&mut rng, TEST_AND_VEC_N);
    let vec_d = random_doc_ids(&mut rng, TEST_AND_VEC_N);
    let vec_cd_and = intersect(&vec_c, &vec_d);
    let vec_e = random_doc_ids(&mut rng, TEST_AND_VEC_N);
    let vec_cde_and = intersect(&vec_cd_and, &vec_e);
    let expected = intersect(&vec_ab_and, &vec_cde_and);

    let mut lookup = MockTermLookup::default();
    lookup.insert("body", "A", vec_a);
    lookup.insert("body", "B", vec_b);
    lookup.insert("body", "C", vec_c);
    lookup.insert("body", "D", vec_d);
    lookup.insert("body", "E", vec_e);

    // (A and B) and ((C and D) and E): flattened to five children.
    let tree = QueryNode::And(vec![
        QueryNode::And(vec![term_node("A"), term_node("B")]),
        QueryNode::And(vec![
            QueryNode::And(vec![term_node("C"), term_node("D")]),
            term_node("E"),
        ]),
    ]);
    let builder = QueryBuilder::new(&lookup);
    let mut result = builder
        .create_search(FullTextQueryContext::new(tree))
        .unwrap()
        .unwrap();

    let and_iter = result
        .as_any()
        .downcast_ref::<AndIterator>()
        .expect("root should be an AndIterator");
    assert_eq!(and_iter.children().len(), 5);

    let mut expected_iter = MockVectorDocIterator::new(expected);
    assert_same_docs(&mut *result, &mut expected_iter, false);
}

#[test]
fn test_or() {
    let mut rng = Rng::new(0x5EED_0002);
    let vec_a = random_doc_ids(&mut rng, TEST_OR_VEC_N);
    let vec_b = random_doc_ids(&mut rng, TEST_OR_VEC_N);
    let vec_ab_or = union(&vec_a, &vec_b);
    let vec_c = random_doc_ids(&mut rng, TEST_OR_VEC_N);
    let vec_d = random_doc_ids(&mut rng, TEST_OR_VEC_N);
    let vec_cd_or = union(&vec_c, &vec_d);
    let vec_e = random_doc_ids(&mut rng, TEST_OR_VEC_N);
    let vec_cde_or = union(&vec_cd_or, &vec_e);
    let expected = union(&vec_ab_or, &vec_cde_or);

    let mut lookup = MockTermLookup::default();
    lookup.insert("body", "A", vec_a);
    lookup.insert("body", "B", vec_b);
    lookup.insert("body", "C", vec_c);
    lookup.insert("body", "D", vec_d);
    lookup.insert("body", "E", vec_e);

    // (A or B) or ((C or D) or E): flattened to five children.
    let tree = QueryNode::Or(vec![
        QueryNode::Or(vec![term_node("A"), term_node("B")]),
        QueryNode::Or(vec![
            QueryNode::Or(vec![term_node("C"), term_node("D")]),
            term_node("E"),
        ]),
    ]);
    let builder = QueryBuilder::new(&lookup);
    let mut result = builder
        .create_search(FullTextQueryContext::new(tree))
        .unwrap()
        .unwrap();

    let or_iter = result
        .as_any()
        .downcast_ref::<OrIterator>()
        .expect("root should be an OrIterator");
    assert_eq!(or_iter.children().len(), 5);

    let mut expected_iter = MockVectorDocIterator::new(expected);
    assert_same_docs(&mut *result, &mut expected_iter, true);
}

#[test]
fn test_and_not() {
    let mut rng = Rng::new(0x5EED_0003);
    let vec_a = random_doc_ids(&mut rng, TEST_OR_VEC_N);
    let vec_b = random_doc_ids(&mut rng, TEST_OR_VEC_N);
    let vec_ab_or = union(&vec_a, &vec_b);
    let vec_c = random_doc_ids(&mut rng, TEST_OR_VEC_N);
    let vec_abc_or = union(&vec_ab_or, &vec_c);
    let vec_d = random_doc_ids(&mut rng, TEST_NOT_VEC_N);
    let vec_abc_d_and_not = difference(&vec_abc_or, &vec_d);
    let vec_e = random_doc_ids(&mut rng, TEST_NOT_VEC_N);
    let expected = difference(&vec_abc_d_and_not, &vec_e);

    let mut lookup = MockTermLookup::default();
    lookup.insert("body", "A", vec_a);
    lookup.insert("body", "B", vec_b);
    lookup.insert("body", "C", vec_c);
    lookup.insert("body", "D", vec_d);
    lookup.insert("body", "E", vec_e);

    // ((A or B or C) and not D) and not E.
    let tree = QueryNode::And(vec![
        QueryNode::And(vec![
            QueryNode::Or(vec![
                QueryNode::Or(vec![term_node("A"), term_node("B")]),
                term_node("C"),
            ]),
            QueryNode::Not(vec![term_node("D")]),
        ]),
        QueryNode::Not(vec![term_node("E")]),
    ]);
    let builder = QueryBuilder::new(&lookup);
    let mut result = builder
        .create_search(FullTextQueryContext::new(tree))
        .unwrap()
        .unwrap();

    let and_not_iter = result
        .as_any()
        .downcast_ref::<AndNotIterator>()
        .expect("root should be an AndNotIterator");
    assert_eq!(and_not_iter.children().len(), 3);
    // The nested "or" is flattened into one three-child OrIterator.
    let child_or = and_not_iter.children()[0]
        .as_any()
        .downcast_ref::<OrIterator>()
        .expect("first child should be an OrIterator");
    assert_eq!(child_or.children().len(), 3);

    let mut expected_iter = MockVectorDocIterator::new(expected);
    assert_same_docs(&mut *result, &mut expected_iter, true);
}

#[test]
fn test_and_not2() {
    let mut rng = Rng::new(0x5EED_0004);
    let vec_a = random_doc_ids(&mut rng, TEST_AND_VEC_N);
    let vec_b = random_doc_ids(&mut rng, TEST_AND_VEC_N);
    let vec_ab_and = intersect(&vec_a, &vec_b);
    let vec_c = random_doc_ids(&mut rng, TEST_NOT_VEC_N);
    let vec_ab_c_and_not = difference(&vec_ab_and, &vec_c);
    let vec_d = random_doc_ids(&mut rng, TEST_AND_VEC_N);
    let vec_abc_d_and = intersect(&vec_ab_c_and_not, &vec_d);
    let vec_e = random_doc_ids(&mut rng, TEST_AND_VEC_N);
    let expected = difference(&vec_abc_d_and, &vec_e);

    let mut lookup = MockTermLookup::default();
    lookup.insert("body", "A", vec_a);
    lookup.insert("body", "B", vec_b);
    lookup.insert("body", "C", vec_c);
    lookup.insert("body", "D", vec_d);
    lookup.insert("body", "E", vec_e);

    // ((A and B and D) and not C) and not E.
    let tree = QueryNode::And(vec![
        QueryNode::And(vec![
            QueryNode::And(vec![
                QueryNode::And(vec![term_node("A"), term_node("B")]),
                QueryNode::Not(vec![term_node("C")]),
            ]),
            term_node("D"),
        ]),
        QueryNode::Not(vec![term_node("E")]),
    ]);
    let builder = QueryBuilder::new(&lookup);
    let mut result = builder
        .create_search(FullTextQueryContext::new(tree))
        .unwrap()
        .unwrap();

    let and_not_iter = result
        .as_any()
        .downcast_ref::<AndNotIterator>()
        .expect("root should be an AndNotIterator");
    assert_eq!(and_not_iter.children().len(), 3);
    // The nested "and" is flattened into one three-child AndIterator.
    let child_and = and_not_iter.children()[0]
        .as_any()
        .downcast_ref::<AndIterator>()
        .expect("first child should be an AndIterator");
    assert_eq!(child_and.children().len(), 3);

    let mut expected_iter = MockVectorDocIterator::new(expected);
    assert_same_docs(&mut *result, &mut expected_iter, true);
}
