use std::{
    io::stdout,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use crossterm::{
    event::{
        self, DisableFocusChange, EnableFocusChange, KeyboardEnhancementFlags,
        PopKeyboardEnhancementFlags, PushKeyboardEnhancementFlags,
    },
    execute,
    terminal::supports_keyboard_enhancement,
};
use fluxemu_frontend::{
    FrontendCore, Platform, SessionId, graphics::PassthroughGraphicsRuntime,
    notification::NotificationReceiver,
};
use fluxemu_graphics::api::software::Software;
use ratatui::{Terminal, backend::CrosstermBackend};
use ratatui_image::picker::Picker;

use crate::{
    external_input::{ExternalInputReceiver, ExternalInputSender, Message},
    frontend::Frontend,
    output::{OutputMonitor, TerminalOutput},
};

const TERMINAL_POLL_INTERVAL: Duration = Duration::from_millis(100);
const IDLE_FRAME_INTERVAL: Duration = Duration::from_millis(250);

pub fn run<P: Platform<GraphicsApi = Software, GraphicsRuntime = PassthroughGraphicsRuntime>>(
    core: FrontendCore<P>,
    session: SessionId,
    notifications: NotificationReceiver,
    external_input: ExternalInputReceiver,
) -> Result<(), Box<dyn std::error::Error>> {
    ratatui::run(|_| {
        let picker = Picker::from_query_stdio().unwrap_or_else(|err| {
            tracing::warn!(
                "Could not query terminal graphics support, falling back to halfblocks: {}",
                err
            );

            Picker::halfblocks()
        });

        tracing::info!(
            "For machine display, {:?} protocol was chosen",
            picker.protocol_type()
        );

        let reports_key_releases = supports_keyboard_enhancement().unwrap_or(false);

        if reports_key_releases {
            execute!(
                stdout(),
                PushKeyboardEnhancementFlags(
                    KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES
                        | KeyboardEnhancementFlags::REPORT_EVENT_TYPES
                        | KeyboardEnhancementFlags::REPORT_ALL_KEYS_AS_ESCAPE_CODES
                )
            )?;
        } else {
            tracing::warn!(
                "Terminal does not report key releases, they will be approximated, this will be \
                 deeply unpleasant"
            );
        }

        execute!(stdout(), EnableFocusChange)?;

        let mut frontend = Frontend::new(
            core,
            session,
            notifications,
            picker,
            reports_key_releases,
            external_input.sender(),
        )?;

        let output = TerminalOutput::new(external_input.sender())?;
        let monitor = output.monitor();
        let mut terminal = Terminal::new(CrosstermBackend::new(output))?;

        let should_stop_reading = Arc::new(AtomicBool::new(false));
        let terminal_reader = std::thread::Builder::new()
            .name("Terminal Input Thread".to_string())
            .spawn({
                let sender = external_input.sender();
                let should_stop_reading = should_stop_reading.clone();

                move || read_terminal_events(sender, &should_stop_reading)
            })?;

        let result = event_loop(&mut terminal, &monitor, &mut frontend, &external_input);

        drop(terminal);

        should_stop_reading.store(true, Ordering::Relaxed);
        let _ = terminal_reader.join();

        execute!(stdout(), DisableFocusChange)?;

        if reports_key_releases {
            execute!(stdout(), PopKeyboardEnhancementFlags)?;
        }

        result
    })
}

fn event_loop<P: Platform<GraphicsApi = Software, GraphicsRuntime = PassthroughGraphicsRuntime>>(
    terminal: &mut Terminal<CrosstermBackend<TerminalOutput>>,
    monitor: &OutputMonitor,
    frontend: &mut Frontend<P>,
    external_input: &ExternalInputReceiver,
) -> Result<(), Box<dyn std::error::Error>> {
    let mut next_frame = Instant::now();

    loop {
        frontend.tick();

        if frontend.exit_requested() {
            return Ok(());
        }

        let output_is_idle = monitor.is_idle();

        if output_is_idle && (frontend.take_redraw_request() || Instant::now() >= next_frame) {
            if frontend.take_clear_request() {
                terminal.clear()?;
            }

            terminal.draw(|frame| frontend.draw(frame))?;
            next_frame = Instant::now() + IDLE_FRAME_INTERVAL;
        }

        let deadline = if output_is_idle {
            Some(
                frontend
                    .next_deadline()
                    .map_or(next_frame, |deadline| deadline.min(next_frame)),
            )
        } else {
            frontend.next_deadline()
        };

        let mut message = external_input.recv_until(deadline);

        while let Some(current_message) = message {
            match current_message {
                Message::TerminalError(err) => return Err(err.into()),
                current_message => frontend.handle_message(current_message),
            }

            message = external_input.try_recv();
        }
    }
}

fn read_terminal_events(sender: ExternalInputSender, should_stop: &AtomicBool) {
    while !should_stop.load(Ordering::Relaxed) {
        let event = match event::poll(TERMINAL_POLL_INTERVAL) {
            Ok(true) => event::read(),
            Ok(false) => continue,
            Err(err) => Err(err),
        };

        match event {
            Ok(event) => sender.send(Message::Terminal(event)),
            Err(err) => {
                sender.send(Message::TerminalError(err));
                return;
            }
        }
    }
}
