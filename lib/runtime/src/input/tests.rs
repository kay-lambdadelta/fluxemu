use fluxemu_input::InputState;

use crate::{input::InputTimeline, scheduler::Period};

fn at(units: u32) -> Period {
    Period::from_num(units)
}

#[test]
fn reads_change_from_its_timestamp_onward() {
    let mut timeline = InputTimeline::new(InputState::RELEASED);
    timeline.insert(at(34), InputState::PRESSED);

    assert_eq!(timeline.at(at(33)), InputState::RELEASED);
    assert_eq!(timeline.at(at(34)), InputState::PRESSED);
    assert_eq!(timeline.at(at(35)), InputState::PRESSED);
}

#[test]
fn out_of_order_inserts_stay_sorted() {
    let mut timeline = InputTimeline::new(InputState::RELEASED);
    timeline.insert(at(68), InputState::RELEASED);
    timeline.insert(at(34), InputState::PRESSED);

    assert_eq!(timeline.at(at(33)), InputState::RELEASED);
    assert_eq!(timeline.at(at(34)), InputState::PRESSED);
    assert_eq!(timeline.at(at(68)), InputState::RELEASED);
}

#[test]
fn insert_at_same_timestamp_replaces() {
    let mut timeline = InputTimeline::new(InputState::RELEASED);
    timeline.insert(at(34), InputState::PRESSED);
    timeline.insert(at(34), InputState::button(0.5));

    assert_eq!(timeline.changes.len(), 1);
    assert_eq!(timeline.at(at(34)), InputState::button(0.5));
}

#[test]
fn settle_folds_changes_up_to_the_bound() {
    let mut timeline = InputTimeline::new(InputState::RELEASED);
    timeline.insert(at(34), InputState::PRESSED);
    timeline.insert(at(68), InputState::RELEASED);

    timeline.settle(at(34));

    assert_eq!(timeline.settled, InputState::PRESSED);
    assert_eq!(timeline.changes, [(at(68), InputState::RELEASED)]);
    assert_eq!(timeline.at(at(34)), InputState::PRESSED);
    assert_eq!(timeline.at(at(68)), InputState::RELEASED);
}

#[test]
fn collapse_keeps_latest_value() {
    let mut timeline = InputTimeline::new(InputState::RELEASED);
    timeline.insert(at(34), InputState::PRESSED);

    timeline.collapse();

    assert!(timeline.changes.is_empty());
    assert_eq!(timeline.at(Period::ZERO), InputState::PRESSED);
}
