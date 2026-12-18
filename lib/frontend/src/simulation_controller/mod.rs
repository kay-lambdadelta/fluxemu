use std::{
    fmt::{self, Debug},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU32, Ordering},
    },
    thread::{JoinHandle, Thread},
    time::Duration,
};

use fluxemu_runtime::{machine::Machine, scheduler::Period};

use crate::{
    audio::mixer::AudioMixer,
    simulation_controller::thread::{SimulationControllerState, simulation_controller_loop},
};

mod thread;

pub const HISTORICAL_SAMPLE_WINDOW: usize = 32;
pub const JITTER_CEILING: f32 = 0.4;
pub const HARDWARE_SPEED_TIME_CONSTANT: Duration = Duration::from_millis(250);
pub const EXPLORATION_CHANGE: Duration = Duration::from_micros(1);
pub const MAX_SCHEDULE_DRIFT: Duration = Duration::from_millis(20);
pub const OVERSHOOT_EMA_ALPHA: f32 = 0.9;
pub const DIMINISHING_RETURNS_ELASTICITY: f32 = 0.4;
pub const MIN_PROBE_DELTA: f32 = 0.05;
pub const PROBE_WINDOW: usize = 64;
pub const PROBE_INTERVAL: Duration = Duration::from_secs(1);

#[derive(Debug)]
pub struct Controller {
    shared: Arc<SharedState>,
    handle: Option<JoinHandle<()>>,
}

impl Drop for Controller {
    fn drop(&mut self) {
        self.shared.should_exit.store(true, Ordering::Relaxed);
        self.shared.paused.store(false, Ordering::Relaxed);

        let handle = self.handle.take().unwrap();
        handle.thread().unpark();

        handle.join().unwrap();
    }
}

impl Controller {
    pub fn new(machine: Arc<Machine>, audio_mixer: Arc<AudioMixer>) -> Self {
        let shared = Arc::new(SharedState {
            paused: AtomicBool::new(true),
            should_exit: AtomicBool::new(false),
            speed: AtomicU32::new(1.0f32.to_bits()),
            speed_adjustment: AtomicU32::new(1.0f32.to_bits()),
            state_generation: AtomicU32::new(0),
            between_runs: Mutex::default(),
            state: Mutex::default(),
        });

        let handle = std::thread::Builder::new()
            .name("simulation_controller".to_string())
            .spawn({
                let shared = shared.clone();

                move || {
                    simulation_controller_loop(machine, audio_mixer, shared);
                }
            })
            .expect("Failed to spawn simulation controller thread");

        Self {
            shared,
            handle: Some(handle),
        }
    }

    pub fn set_paused(&self, paused: bool) {
        self.shared.paused.store(paused, Ordering::Relaxed);

        self.handle.as_ref().unwrap().thread().unpark();
    }

    pub fn get_paused(&self) -> bool {
        self.shared.paused.load(Ordering::Relaxed)
    }

    pub fn set_speed(&self, speed: f32) {
        if !speed.is_finite() || speed <= 0.0 {
            tracing::error!("Ignoring invalid simulation speed {}", speed);

            return;
        }

        self.shared.speed.store(speed.to_bits(), Ordering::Relaxed);
    }

    pub fn get_speed(&self) -> f32 {
        f32::from_bits(self.shared.speed.load(Ordering::Relaxed))
    }

    pub fn set_between_runs(&self, hook: Option<BetweenRunsHook>) {
        let unset = hook.is_none();
        *self.shared.between_runs.lock().unwrap() = hook.map(HookSlot);

        if unset {
            self.shared
                .speed_adjustment
                .store(1.0f32.to_bits(), Ordering::Relaxed);
        }

        self.handle.as_ref().unwrap().thread().unpark();
    }

    pub fn state_generation(&self) -> u32 {
        self.shared.state_generation.load(Ordering::Acquire)
    }

    pub fn bump_state_generation(&self) {
        self.shared.state_generation.fetch_add(1, Ordering::AcqRel);
    }

    pub fn hold_waker(&self) -> HoldWaker {
        HoldWaker(self.handle.as_ref().unwrap().thread().clone())
    }

    pub fn get_state_snapshot(&self) -> SimulationControllerState {
        self.shared.state.lock().unwrap().clone()
    }
}

#[derive(Debug, Clone)]
pub struct HoldWaker(Thread);

impl HoldWaker {
    pub fn wake(&self) {
        self.0.unpark();
    }
}

pub type BetweenRunsHook = Box<dyn FnMut(&mut BetweenRuns<'_>) + Send>;

struct HookSlot(BetweenRunsHook);

impl Debug for HookSlot {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("BetweenRunsHook")
    }
}

pub struct BetweenRuns<'a> {
    machine: &'a Arc<Machine>,
    audio_mixer: &'a AudioMixer,
    speed_adjustment: &'a AtomicU32,
    state_generation: &'a AtomicU32,
    hold: bool,
    run_limit: Option<Period>,
}

impl BetweenRuns<'_> {
    pub fn machine(&self) -> &Arc<Machine> {
        self.machine
    }

    pub fn state_generation(&self) -> u32 {
        self.state_generation.load(Ordering::Acquire)
    }

    pub fn discard_machine_samples(&self) {
        self.audio_mixer
            .discard_machine_samples(&self.machine.enter_runtime());
    }

    pub fn set_speed_adjustment(&self, adjustment: f32) {
        if !adjustment.is_finite() || adjustment <= 0.0 {
            tracing::error!("Ignoring invalid speed adjustment {}", adjustment);

            return;
        }

        self.speed_adjustment
            .store(adjustment.to_bits(), Ordering::Relaxed);
    }

    pub fn hold(&mut self) {
        self.hold = true;
    }

    pub fn limit_run(&mut self, limit: Period) {
        self.run_limit = Some(self.run_limit.map_or(limit, |current| current.min(limit)));
    }
}

#[derive(Debug)]
struct SharedState {
    paused: AtomicBool,
    should_exit: AtomicBool,
    speed: AtomicU32,
    speed_adjustment: AtomicU32,
    state_generation: AtomicU32,
    between_runs: Mutex<Option<HookSlot>>,
    state: Mutex<SimulationControllerState>,
}
