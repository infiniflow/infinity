use super::*;

/// The `Error::Invalid` message of a failed call (`UnrecoverableError`'s
/// text in the reference).
fn invalid_message<T: std::fmt::Debug>(r: Result<T>) -> String {
    match r {
        Err(Error::Invalid(m)) => m,
        other => panic!("expected an invalid-argument error, got {other:?}"),
    }
}

/// `src/unit_test/main/query_profiler_ut.cpp::QueryProfilerTest/test1`.
#[test]
fn query_phase_names_match_the_reference() {
    assert_eq!(QueryPhase::Parser.as_str().unwrap(), "Parser");
    assert_eq!(QueryPhase::LogicalPlan.as_str().unwrap(), "LogicalPlan");
    assert_eq!(QueryPhase::Optimizer.as_str().unwrap(), "Optimizer");
    assert_eq!(QueryPhase::PhysicalPlan.as_str().unwrap(), "PhysicalPlan");
    assert_eq!(QueryPhase::PipelineBuild.as_str().unwrap(), "PipelineBuild");
    assert_eq!(QueryPhase::TaskBuild.as_str().unwrap(), "TaskBuild");
    assert_eq!(QueryPhase::Execution.as_str().unwrap(), "Execution");
    assert_eq!(
        invalid_message(QueryPhase::Invalid.as_str()),
        "Invalid query phase in query profiler"
    );
}

/// `QueryProfilerTest/test2`: the default profiler is disabled, so phase
/// errors are unreachable (as in the reference, where `enable_{}` is
/// false).
#[test]
fn default_profiler_ignores_phase_transitions() {
    let mut profiler = QueryProfiler::new();
    assert!(profiler.stop_phase(QueryPhase::Parser).is_ok());
    assert!(profiler.start_phase(QueryPhase::Parser).is_ok());
    assert!(profiler.start_phase(QueryPhase::LogicalPlan).is_ok());
}

/// An enabled profiler enforces the reference's phase state machine.
#[test]
fn enabled_profiler_enforces_phase_order() {
    let mut profiler = QueryProfiler::with_enable(true);
    assert_eq!(
        invalid_message(profiler.stop_phase(QueryPhase::Parser)),
        "Query phase isn't started, yet"
    );
    profiler.start_phase(QueryPhase::Parser).unwrap();
    assert_eq!(
        invalid_message(profiler.start_phase(QueryPhase::LogicalPlan)),
        "Can't start new query phase before current phase(Parser) is finished"
    );
    profiler.stop_phase(QueryPhase::Parser).unwrap();
    profiler.start_phase(QueryPhase::LogicalPlan).unwrap();
    profiler.stop_phase(QueryPhase::LogicalPlan).unwrap();
    profiler.stop();
    assert!(profiler.to_string().contains("Parser: "));
}

/// `QueryProfilerTest/test3`: every phase and optimizer rule records time.
#[test]
fn all_phases_and_optimizer_rules_record_time() {
    let mut profiler = QueryProfiler::with_enable(true);
    for phase in [
        QueryPhase::Parser,
        QueryPhase::LogicalPlan,
        QueryPhase::PhysicalPlan,
        QueryPhase::PipelineBuild,
        QueryPhase::TaskBuild,
        QueryPhase::Execution,
    ] {
        profiler.start_phase(phase).unwrap();
        profiler.stop_phase(phase).unwrap();
    }
    profiler.start_phase(QueryPhase::Optimizer).unwrap();
    for rule in [
        "OptimizerRule1",
        "OptimizerRule2",
        "OptimizerRule3",
        "OptimizerRule4",
    ] {
        profiler.optimizer_mut().start_rule(rule);
        profiler.optimizer_mut().stop_rule();
    }
    profiler.stop_phase(QueryPhase::Optimizer).unwrap();
    let text = profiler.to_string();
    assert!(text.contains("Optimizer: "));
    assert!(text.contains("    OptimizerRule1: "));
}

/// `ProfileHistory` keeps the newest profiles up to its capacity.
#[test]
fn history_keeps_the_newest_profiles() {
    let history = ProfileHistory::new(2);
    for _ in 0..3 {
        history.enqueue(Arc::new(QueryProfiler::new()));
    }
    assert_eq!(history.get_elements().len(), 2);
    assert!(history.get_element(2).is_none());
    history.resize(1);
    assert_eq!(history.history_capacity(), 1);
    assert_eq!(history.get_elements().len(), 1);
    history.resize(0);
    assert!(history.get_elements().is_empty());
}

/// Task profiling records one timing per operator and rejects nesting.
#[test]
fn task_profiler_records_operator_timings() {
    let mut task = TaskProfiler::new(
        TaskBinding {
            fragment_id: 0,
            task_id: 1,
        },
        true,
        2,
    );
    assert!(task.enable());
    task.start_operator("Projection").unwrap();
    assert!(task.start_operator("Filter").is_err());
    task.stop_operator(3, 120, 2).unwrap();
    assert_eq!(task.timings.len(), 1);
    assert_eq!(task.timings[0].name, "Projection");
    assert_eq!(task.timings[0].input_rows, 3);
    assert_eq!(task.timings[0].output_rows, 2);
    assert!(task.stop_operator(0, 0, 0).is_err());
}
