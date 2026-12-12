use std::{error::Error, sync::Arc};

use fluxemu_input::{InputId, InputState};
use fluxemu_platform::Platform;
use serde::{Deserialize, Serialize};

use crate::{
    component::{Component, ComponentHandle, config::ComponentConfig},
    graphics::Submitter,
    input::{GuestInput, GuestInputDevice, InputTimeline},
    machine::{Machine, builder::ComponentBuilder},
    scheduler::Period,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
enum TestButton {
    Fire,
}

impl GuestInput for TestButton {
    fn all() -> impl Iterator<Item = Self> {
        [Self::Fire].into_iter()
    }
}

#[derive(Debug)]
struct TestPad {
    device: Arc<GuestInputDevice<TestButton>>,
}

impl Component for TestPad {
    type Event = ();
    type Save = ();
    type Snapshot = ();
}

#[derive(Debug)]
struct TestPadConfig;

impl<P: Platform> ComponentConfig<P> for TestPadConfig {
    type Component = TestPad;

    fn build_component(
        self,
        component_builder: ComponentBuilder<P, Self::Component>,
    ) -> Result<Self::Component, Box<dyn Error>> {
        let (_, device) = component_builder.input("pad", [] as [(InputId, TestButton); 0]);

        Ok(TestPad { device })
    }
}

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
fn reset_drops_pending_changes() {
    let mut timeline = InputTimeline::new(InputState::RELEASED);
    timeline.insert(at(34), InputState::PRESSED);

    timeline.reset(InputState::button(0.5));

    assert!(timeline.changes.is_empty());
    assert_eq!(timeline.at(at(34)), InputState::button(0.5));
}

fn fire_held(machine: &Arc<Machine>, pad: &ComponentHandle<TestPad>) -> bool {
    let runtime = machine.enter_runtime();

    runtime
        .component_registry()
        .interact_handle(pad, runtime.safe_advance_timestamp(), |pad| {
            pad.device.is_held(TestButton::Fire)
        })
        .unwrap()
}

fn set_fire(machine: &Arc<Machine>, state: InputState) {
    let runtime = machine.enter_runtime();
    let path = runtime.input_devices().keys().next().unwrap().clone();
    let input = ron::value::RawValue::from_rust(&TestButton::Fire).unwrap();

    runtime.insert_inputs(&path, [(&*input, state)]);
}

#[test]
fn snapshot_restores_input_state() {
    let (machine, pad) = Machine::build_test_minimal()
        .component("pad", TestPadConfig)
        .unwrap();
    let machine = machine.seal().build(Submitter::headless());

    set_fire(&machine, InputState::PRESSED);

    let mut snapshot = Vec::new();
    machine
        .enter_runtime_exclusive()
        .store_snapshot(&mut snapshot)
        .unwrap();

    set_fire(&machine, InputState::RELEASED);
    assert!(!fire_held(&machine, &pad));

    machine
        .enter_runtime_exclusive()
        .load_snapshot(&snapshot, true)
        .unwrap();

    assert!(fire_held(&machine, &pad));
}
