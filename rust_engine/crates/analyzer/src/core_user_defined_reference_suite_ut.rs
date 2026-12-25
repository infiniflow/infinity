//! Ports of `src/unit_test/common/analyzer/user_defined_analyzer_ut_nimpl.cpp`
//! (`UserDefinedAnalyzerTest`) and `user_defined_term_weight_nimpl.cpp`
//! (`UserDefinedTermWeightTest`).
//!
//! The C++ scripts map to registrations as follows:
//! * `uda1.py` — `analyze` returns `str.split()`;
//! * `uda2.py` — does not exist;
//! * `uda3.py` — defines `analyze1`, not `analyze`;
//! * `uda4.py` — `analyze` returns an integer;
//! * `uda5.py` — `term_weight` returns `{a:1, b:2, c:3}`;
//! * `uda6.py` — `term_weight` returns an integer.

use super::*;

const UDA1: &str = "test/data/scripts/uda1.py";
const UDA2: &str = "test/data/scripts/uda2.py";
const UDA3: &str = "test/data/scripts/uda3.py";
const UDA4: &str = "test/data/scripts/uda4.py";
const UDA5: &str = "test/data/scripts/uda5.py";
const UDA6: &str = "test/data/scripts/uda6.py";

fn scripts() -> UserDefinedScripts {
    let scripts = UserDefinedScripts::new();
    scripts.register_analyzer("uda1", |text| {
        Ok(text.split_whitespace().map(str::to_string).collect())
    });
    // uda3 exports `analyze1` only, so it has no `analyze` callable.
    scripts.register_module("uda3");
    scripts.register_analyzer("uda4", |_| Err(UserDefinedError::InvalidReturn));
    scripts.register_term_weight("uda5", |_| {
        Ok(HashMap::from([
            ("a".to_string(), 1.0),
            ("b".to_string(), 2.0),
            ("c".to_string(), 3.0),
        ]))
    });
    scripts.register_term_weight("uda6", |_| Err(UserDefinedError::InvalidReturn));
    scripts
}

fn assert_split_terms(analyzer: &UserDefinedAnalyzer<'_>) {
    let term_vector = analyzer.analyze("text1 text2 text3").unwrap();
    assert_eq!(term_vector.len(), 3);
    assert_eq!(term_vector[0], "text1");
    assert_eq!(term_vector[1], "text2");
    assert_eq!(term_vector[2], "text3");
}

fn assert_term_weights(term_weight: &UserDefinedTermWeight<'_>) {
    let tokens = vec![
        "text1".to_string(),
        "text2".to_string(),
        "text3".to_string(),
    ];
    let term_map = term_weight.run(&tokens).unwrap();
    assert_eq!(term_map.len(), 3);
    assert_eq!(term_map["a"], 1.0);
    assert_eq!(term_map["b"], 2.0);
    assert_eq!(term_map["c"], 3.0);
}

/// C++: `UserDefinedAnalyzerTest.test1`.
#[test]
fn user_defined_analyzer_test1() {
    let scripts = scripts();
    let analyzer = UserDefinedAnalyzer::new(&scripts, UDA1);
    assert_split_terms(&analyzer);
}

/// C++: `UserDefinedAnalyzerTest.test2` — one worker thread.
#[test]
fn user_defined_analyzer_test2() {
    let scripts = scripts();
    std::thread::scope(|scope| {
        scope.spawn(|| {
            let analyzer = UserDefinedAnalyzer::new(&scripts, UDA1);
            assert_split_terms(&analyzer);
        });
    });
}

/// C++: `UserDefinedAnalyzerTest.test3` — `uda2.py` does not exist.
#[test]
fn user_defined_analyzer_test3() {
    let scripts = scripts();
    let analyzer = UserDefinedAnalyzer::new(&scripts, UDA2);
    let error = analyzer.analyze("").unwrap_err();
    assert_eq!(error.code(), FAIL_TO_RUN_PYTHON);
    assert_eq!(error, UserDefinedError::MissingModule);
}

/// C++: `UserDefinedAnalyzerTest.test4` — `uda3.py` has no `analyze`.
#[test]
fn user_defined_analyzer_test4() {
    let scripts = scripts();
    let analyzer = UserDefinedAnalyzer::new(&scripts, UDA3);
    let error = analyzer.analyze("").unwrap_err();
    assert_eq!(error.code(), FAIL_TO_RUN_PYTHON);
    assert_eq!(error, UserDefinedError::MissingFunction);
}

/// C++: `UserDefinedAnalyzerTest.test5` — `uda4.py` returns an integer.
#[test]
fn user_defined_analyzer_test5() {
    let scripts = scripts();
    let analyzer = UserDefinedAnalyzer::new(&scripts, UDA4);
    let error = analyzer.analyze("text1 text2 text3").unwrap_err();
    assert_eq!(error.code(), FAIL_TO_RUN_PYTHON);
    assert_eq!(error, UserDefinedError::InvalidReturn);
}

/// C++: `UserDefinedTermWeightTest.test1`.
#[test]
fn user_defined_term_weight_test1() {
    let scripts = scripts();
    let term_weight = UserDefinedTermWeight::new(&scripts, UDA5);
    assert_term_weights(&term_weight);
}

/// C++: `UserDefinedTermWeightTest.test2` — four worker threads.
#[test]
fn user_defined_term_weight_test2() {
    let scripts = scripts();
    std::thread::scope(|scope| {
        for _ in 0..4 {
            scope.spawn(|| {
                let term_weight = UserDefinedTermWeight::new(&scripts, UDA5);
                assert_term_weights(&term_weight);
            });
        }
    });
}

/// C++: `UserDefinedTermWeightTest.test3` — `uda2.py` does not exist.
#[test]
fn user_defined_term_weight_test3() {
    let scripts = scripts();
    let term_weight = UserDefinedTermWeight::new(&scripts, UDA2);
    let error = term_weight.run(&[]).unwrap_err();
    assert_eq!(error.code(), FAIL_TO_RUN_PYTHON);
    assert_eq!(error, UserDefinedError::MissingModule);
}

/// C++: `UserDefinedTermWeightTest.test4` — `uda3.py` has no `term_weight`.
#[test]
fn user_defined_term_weight_test4() {
    let scripts = scripts();
    let term_weight = UserDefinedTermWeight::new(&scripts, UDA3);
    let error = term_weight.run(&[]).unwrap_err();
    assert_eq!(error.code(), FAIL_TO_RUN_PYTHON);
    assert_eq!(error, UserDefinedError::MissingFunction);
}

/// C++: `UserDefinedTermWeightTest.test5` — `uda6.py` returns an integer.
#[test]
fn user_defined_term_weight_test5() {
    let scripts = scripts();
    let term_weight = UserDefinedTermWeight::new(&scripts, UDA6);
    let tokens = vec![
        "text1".to_string(),
        "text2".to_string(),
        "text3".to_string(),
    ];
    let error = term_weight.run(&tokens).unwrap_err();
    assert_eq!(error.code(), FAIL_TO_RUN_PYTHON);
    assert_eq!(error, UserDefinedError::InvalidReturn);
}
