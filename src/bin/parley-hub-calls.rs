//! Parley Hub's Teams calls helper. The app starts it beside a signed-in
//! Teams account and talks to it over stdin and stdout
//! (`teams_call_wire`). It runs rusty-teams' call engine, which places and
//! answers calls over Teams' own signalling and carries the sound over
//! WebRTC, and borrows the app's signed-in web view for the engine's tokens.
//!
//! It is a program of its own because libwebrtc carries BoringSSL, whose
//! symbols clash with the OpenSSL that encrypts the app's archive. It reads
//! no chats and stores nothing. Windows only, as Teams sign-in is.

#![cfg_attr(windows, windows_subsystem = "windows")]

#[path = "../teams_call_wire.rs"]
#[allow(dead_code)]
mod wire;

#[cfg(windows)]
fn main() {
    helper::main();
}

#[cfg(not(windows))]
fn main() {
    eprintln!("Teams calls are only available on Windows.");
    std::process::exit(2);
}

#[cfg(windows)]
mod helper {
    use std::collections::HashMap;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};

    use serde_json::Value;
    use teams_calling::{
        AcceptMode, CallCommand, CallEngine, CallHandle, CallSpec, CallState, Callee, EndKind,
        EndReason, EngineConfig, EngineEvent, MuteCommand, Progress, RosterEntry, TileDetail,
        VideoKey, VideoWant,
    };
    use teams_session::{App, BoxFuture, Diagnosis, OpenedTab, TabChannel, TabEvent, Transport};
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::sync::{mpsc, oneshot};

    use super::wire::{
        self, Ask, Frame, FromHelper, ToHelper, WireEnd, WireError, WirePerson, WireResult,
    };

    /// The most pictures a second each video sends the app: enough for a
    /// face, and a quarter of what a 640-pixel picture at 30 would cost.
    const FRAME_GAP: Duration = Duration::from_millis(66);

    /// The most pictures a second of a shared screen: each is the size of
    /// the screen, and slides and documents need few.
    const SCREEN_GAP: Duration = Duration::from_millis(100);

    /// Frames waiting for the video pipe; past these, newer ones are dropped
    /// rather than held, so a slow app never sees old pictures.
    const FRAMES_QUEUED: usize = 4;

    pub fn main() {
        log::set_logger(&LOGGER).ok();
        log::set_max_level(log::LevelFilter::Info);
        let runtime = match tokio::runtime::Runtime::new() {
            Ok(runtime) => runtime,
            Err(error) => {
                eprintln!("ERROR parley-hub-calls: no runtime: {error}");
                std::process::exit(1);
            }
        };
        let code = runtime.block_on(run());
        // The engine's tasks may still hold the runtime; leave without them.
        std::process::exit(code);
    }

    /// Writes the engine's log to stderr, where the app picks it up.
    struct Logger;
    static LOGGER: Logger = Logger;

    impl log::Log for Logger {
        fn enabled(&self, metadata: &log::Metadata) -> bool {
            metadata.level() <= log::Level::Info
        }
        fn log(&self, record: &log::Record) {
            if self.enabled(record.metadata()) {
                eprintln!("{} {}: {}", record.level(), record.target(), record.args());
            }
        }
        fn flush(&self) {}
    }

    /// The app's end of the pipe: questions waiting for their answer and the
    /// tabs whose events come back.
    struct Pipe {
        out: mpsc::UnboundedSender<FromHelper>,
        asked: Mutex<HashMap<u64, oneshot::Sender<WireResult>>>,
        tabs: Mutex<HashMap<u64, mpsc::UnboundedSender<TabEvent>>>,
        next: AtomicU64,
    }

    impl Pipe {
        async fn ask(&self, ask: Ask) -> teams_session::Result<Value> {
            let id = self.next.fetch_add(1, Ordering::Relaxed);
            let (answer, answered) = oneshot::channel();
            self.asked.lock().expect("asked lock").insert(id, answer);
            if self.out.send(FromHelper::Ask { id, ask }).is_err() {
                return Err(teams_session::Error::Cdp("Parley Hub is gone".into()));
            }
            match answered.await {
                Ok(WireResult::Ok { value }) => Ok(value),
                Ok(WireResult::Err { error }) => Err(session_error(error)),
                Err(_) => Err(teams_session::Error::Cdp("Parley Hub is gone".into())),
            }
        }

        fn reply(&self, id: u64, result: WireResult) {
            if let Some(answer) = self.asked.lock().expect("asked lock").remove(&id) {
                let _ = answer.send(result);
            }
        }

        fn tab_event(&self, tab: u64, method: String, params: Value) {
            if let Some(sink) = self.tabs.lock().expect("tabs lock").get(&tab) {
                let _ = sink.send(TabEvent { method, params });
            }
        }

        fn tab_closed(&self, tab: u64) {
            self.tabs.lock().expect("tabs lock").remove(&tab);
        }
    }

    fn session_error(error: WireError) -> teams_session::Error {
        match error {
            WireError::NoAppTab => teams_session::Error::NoAppTab,
            WireError::LoginRequired { detail } => teams_session::Error::LoginRequired(detail),
            WireError::NoFreshToken { scope, detail } => {
                teams_session::Error::NoFreshToken { scope, detail }
            }
            WireError::WriteInterrupted { detail } => {
                teams_session::Error::WriteInterrupted(detail)
            }
            WireError::Other { detail } => teams_session::Error::Cdp(detail),
        }
    }

    /// The app's signed-in web view, reached through the pipe.
    struct PipeTransport {
        pipe: Arc<Pipe>,
        cdp: bool,
    }

    impl Transport for PipeTransport {
        fn check(&self) -> BoxFuture<'_, teams_session::Result<()>> {
            Box::pin(async move { self.pipe.ask(Ask::Check).await.map(drop) })
        }

        fn open(
            &self,
            _app: App,
            with_events: bool,
        ) -> BoxFuture<'_, teams_session::Result<Option<OpenedTab>>> {
            Box::pin(async move {
                let tab = self.pipe.next.fetch_add(1, Ordering::Relaxed);
                let channel = TabChannel::new(with_events);
                if let Some(sink) = channel.event_sink {
                    self.pipe.tabs.lock().expect("tabs lock").insert(tab, sink);
                }
                let opened = self.pipe.ask(Ask::Open { tab, with_events }).await;
                if !matches!(opened, Ok(Value::Bool(true))) {
                    self.pipe.tab_closed(tab);
                    return opened.map(|_| None);
                }
                let pipe = self.pipe.clone();
                let mut commands = channel.commands;
                tokio::spawn(async move {
                    while let Some(command) = commands.recv().await {
                        let pipe = pipe.clone();
                        tokio::spawn(async move {
                            let ask = Ask::TabCall {
                                tab,
                                method: command.method.clone(),
                                params: command.params.clone(),
                            };
                            let outcome = pipe.ask(ask).await;
                            command.respond(outcome);
                        });
                    }
                    // Every control of the tab is gone: the app may let it go.
                    pipe.tab_closed(tab);
                    let _ = pipe.out.send(FromHelper::CloseTab { tab });
                });
                Ok(Some((channel.control, channel.events)))
            })
        }

        fn wake(&self, _app: App) -> BoxFuture<'_, teams_session::Result<()>> {
            Box::pin(async move { self.pipe.ask(Ask::Wake).await.map(drop) })
        }

        fn diagnose(&self) -> BoxFuture<'_, teams_session::Result<Diagnosis>> {
            Box::pin(async move {
                let value = self.pipe.ask(Ask::Diagnose).await?;
                let flag = |name: &str| value.get(name).and_then(Value::as_bool) == Some(true);
                Ok(Diagnosis {
                    login_pending: flag("login_pending"),
                    app_tab_open: flag("app_tab_open"),
                })
            })
        }

        fn supports_cdp(&self) -> bool {
            self.cdp
        }

        fn hold(&self, _app: App, held: bool) {
            let _ = self.pipe.out.send(FromHelper::Hold { held });
        }
    }

    /// The call on screen, as the engine knows it.
    #[derive(Default)]
    struct Call {
        handle: Option<CallHandle>,
        ring: Option<u64>,
        /// Our own id on the call, which its roster lists too.
        own: Option<String>,
        /// The people whose video we asked the engine for.
        wants: Vec<VideoWant>,
        /// When each picture last went to the app.
        sent: HashMap<Option<String>, Instant>,
    }

    impl Call {
        fn busy(&self) -> bool {
            self.handle.is_some() || self.ring.is_some()
        }

        /// Forgets what belonged to the call that ended.
        fn reset(&mut self) {
            self.handle = None;
            self.wants.clear();
            self.sent.clear();
        }
    }

    /// Opens the app's video pipe and hands back where frames go. Frames
    /// that do not fit the queue are dropped.
    async fn video_pipe(name: &str) -> Option<mpsc::Sender<Vec<u8>>> {
        use tokio::net::windows::named_pipe::ClientOptions;
        let mut pipe = None;
        for _ in 0..50 {
            match ClientOptions::new().read(false).open(name) {
                Ok(opened) => {
                    pipe = Some(opened);
                    break;
                }
                Err(error) => {
                    log::debug!("parley-hub-calls: the video pipe is not open yet: {error}");
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
            }
        }
        let Some(mut pipe) = pipe else {
            log::warn!("parley-hub-calls: no video pipe; calls go without pictures");
            return None;
        };
        let (frames, mut queued) = mpsc::channel::<Vec<u8>>(FRAMES_QUEUED);
        tokio::spawn(async move {
            while let Some(frame) = queued.recv().await {
                if pipe.write_all(&frame).await.is_err() {
                    log::warn!("parley-hub-calls: the video pipe closed");
                    return;
                }
            }
        });
        Some(frames)
    }

    async fn run() -> i32 {
        let arguments: Vec<String> = std::env::args().collect();
        let cdp = !arguments.iter().any(|argument| argument == "--no-cdp");
        let video_pipe_name = arguments
            .iter()
            .position(|argument| argument == "--video-pipe")
            .and_then(|at| arguments.get(at + 1))
            .cloned();
        let (out, mut outgoing) = mpsc::unbounded_channel::<FromHelper>();
        // One writer, so lines never interleave.
        tokio::spawn(async move {
            let mut stdout = tokio::io::stdout();
            while let Some(message) = outgoing.recv().await {
                let mut line = wire::encode(&message);
                line.push('\n');
                if stdout.write_all(line.as_bytes()).await.is_err() || stdout.flush().await.is_err()
                {
                    break;
                }
            }
        });
        let pipe = Arc::new(Pipe {
            out: out.clone(),
            asked: Mutex::new(HashMap::new()),
            tabs: Mutex::new(HashMap::new()),
            next: AtomicU64::new(1),
        });
        // The app's requests; replies and tab events go straight to the pipe,
        // so the engine's start can be answered while it waits for them.
        let (requests, mut requested) = mpsc::unbounded_channel::<ToHelper>();
        {
            let pipe = pipe.clone();
            tokio::spawn(async move {
                let mut lines = BufReader::new(tokio::io::stdin()).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    match wire::decode::<ToHelper>(&line) {
                        Some(ToHelper::Reply { id, result }) => pipe.reply(id, result),
                        Some(ToHelper::TabEvent {
                            tab,
                            method,
                            params,
                        }) => pipe.tab_event(tab, method, params),
                        Some(ToHelper::TabClosed { tab }) => pipe.tab_closed(tab),
                        Some(request) => {
                            let _ = requests.send(request);
                        }
                        None => log::warn!("parley-hub-calls: a line that is no message"),
                    }
                }
                // stdin closed: the app is gone, and so are we, even while
                // the engine still waits for an answer that cannot come.
                drop(requests);
                std::process::exit(0);
            });
        }
        teams_session::ensure_crypto_provider();
        let transport: Arc<dyn Transport> = Arc::new(PipeTransport { pipe, cdp });
        let (engine, mut events) = match start(transport).await {
            Ok(started) => started,
            Err(reason) => {
                let _ = out.send(FromHelper::EngineFailed { reason });
                tokio::time::sleep(std::time::Duration::from_millis(200)).await;
                return 1;
            }
        };
        let frames = match &video_pipe_name {
            Some(name) => video_pipe(name).await,
            None => None,
        };
        let _ = out.send(FromHelper::Ready);
        let mut call = Call::default();
        loop {
            let update = async {
                match call.handle.as_mut() {
                    Some(handle) => handle.updates.recv().await,
                    None => std::future::pending().await,
                }
            };
            tokio::select! {
                request = requested.recv() => {
                    let Some(request) = request else { break };
                    handle_request(&engine, &mut call, request, &out).await;
                }
                event = events.recv() => {
                    let Some(event) = event else { break };
                    handle_event(&mut call, event, &out);
                }
                update = update => match update {
                    Some(update) => apply(&mut call, update, &out, frames.as_ref()),
                    None => {
                        call.reset();
                        let _ = out.send(FromHelper::Gone);
                    }
                }
            }
        }
        if let Some(handle) = &call.handle {
            let _ = handle.commands.send(CallCommand::Hangup);
        }
        engine.stop().await;
        0
    }

    /// Starts the engine on two sessions of its own over the app's web view.
    async fn start(
        transport: Arc<dyn Transport>,
    ) -> Result<(CallEngine, mpsc::UnboundedReceiver<EngineEvent>), String> {
        let config = teams_session::SessionConfig::for_app;
        let session = teams_session::Session::with_transport(transport.clone(), config())
            .await
            .map_err(|error| error.to_string())?;
        let poll = teams_session::Session::with_transport(transport, config())
            .await
            .map_err(|error| error.to_string())?;
        let config = EngineConfig {
            ringable: true,
            dump_dir: None,
            ..EngineConfig::default()
        };
        CallEngine::start(session, poll, config)
            .await
            .map_err(|error| error.to_string())
    }

    /// Lets a call go while it hangs up, without holding up the next one.
    fn let_go(handle: CallHandle) {
        let _ = handle.commands.send(CallCommand::Hangup);
        tokio::spawn(async move {
            let mut handle = handle;
            while handle.updates.recv().await.is_some() {}
        });
    }

    async fn handle_request(
        engine: &CallEngine,
        call: &mut Call,
        request: ToHelper,
        out: &mpsc::UnboundedSender<FromHelper>,
    ) {
        match request {
            ToHelper::Place {
                chat,
                callees,
                video,
            } => {
                if call.busy() || callees.is_empty() {
                    let _ = out.send(FromHelper::Ended {
                        reason: WireEnd::Failed,
                    });
                    return;
                }
                let spec = CallSpec::People {
                    callees: callees
                        .into_iter()
                        .map(|callee| Callee {
                            mri: callee.mri,
                            display_name: callee.name,
                        })
                        .collect(),
                    thread_id: chat,
                };
                call.handle = Some(if video {
                    engine.start_video_call(spec)
                } else {
                    engine.start_call(spec)
                });
            }
            ToHelper::Join { chat, video } => {
                if call.busy() {
                    let _ = out.send(FromHelper::Ended {
                        reason: WireEnd::Failed,
                    });
                    return;
                }
                let session = engine.session();
                let meeting = match teams_calling::meeting::fetch_live_meeting(&session, &chat)
                    .await
                {
                    Ok(meeting) => meeting,
                    Err(error) => {
                        log::warn!("parley-hub-calls: could not read the meeting's state: {error}");
                        let _ = out.send(FromHelper::Ended {
                            reason: WireEnd::Failed,
                        });
                        return;
                    }
                };
                let Some(target) = meeting.and_then(|meeting| meeting.target()) else {
                    let _ = out.send(FromHelper::NotRunning);
                    return;
                };
                let spec = CallSpec::Meeting(target);
                call.handle = Some(if video {
                    engine.start_video_call(spec)
                } else {
                    engine.start_call(spec)
                });
            }
            ToHelper::Answer { video } => {
                let Some(ring) = call.ring.take() else { return };
                let mode = if video {
                    AcceptMode::Video
                } else {
                    AcceptMode::Audio
                };
                match engine.accept_ring(ring, mode).await {
                    Some(handle) => call.handle = Some(handle),
                    None => {
                        let _ = out.send(FromHelper::AnswerFailed);
                    }
                }
            }
            ToHelper::Decline => {
                if let Some(ring) = call.ring.take() {
                    engine.decline_ring(ring);
                }
            }
            ToHelper::Hangup => {
                if let Some(ring) = call.ring.take() {
                    engine.decline_ring(ring);
                }
                if let Some(handle) = call.handle.take() {
                    let_go(handle);
                }
            }
            ToHelper::Mute { muted } => {
                if let Some(handle) = &call.handle {
                    let command = if muted {
                        MuteCommand::Mute
                    } else {
                        MuteCommand::Unmute
                    };
                    let _ = handle.commands.send(CallCommand::Mute(command));
                }
            }
            ToHelper::Camera { on } => {
                if let Some(handle) = &call.handle {
                    let _ = handle.commands.send(CallCommand::SetCamera(on));
                }
            }
            ToHelper::Reply { .. } | ToHelper::TabEvent { .. } | ToHelper::TabClosed { .. } => {}
        }
    }

    fn handle_event(call: &mut Call, event: EngineEvent, out: &mpsc::UnboundedSender<FromHelper>) {
        match event {
            EngineEvent::Incoming(ring) => {
                if call.busy() {
                    // Busy here: it keeps ringing on the person's other devices.
                    return;
                }
                call.ring = Some(ring.ring_id);
                let _ = out.send(FromHelper::Incoming {
                    caller_mri: ring.caller.mri,
                    caller_name: ring.caller.display_name,
                    thread_id: ring.thread_id,
                    is_group: ring.is_group,
                    video: ring.video,
                });
            }
            EngineEvent::RingEnded { ring_id, kind, .. } => {
                if call.ring == Some(ring_id) {
                    call.ring = None;
                    let _ = out.send(FromHelper::RingEnded {
                        kind: end_kind(&kind),
                    });
                }
            }
        }
    }

    fn apply(
        call: &mut Call,
        update: teams_calling::CallUpdate,
        out: &mpsc::UnboundedSender<FromHelper>,
        frames: Option<&mpsc::Sender<Vec<u8>>>,
    ) {
        use teams_calling::CallUpdate as Engine;
        let news = match update {
            Engine::Progress(Progress::Calling) => FromHelper::Progress { ringing: false },
            Engine::Progress(Progress::Ringing) => FromHelper::Progress { ringing: true },
            Engine::Muted(muted) => FromHelper::Muted { muted },
            Engine::State(CallState::Connecting) => FromHelper::Connecting,
            Engine::State(CallState::Connected { .. }) => FromHelper::Connected,
            Engine::State(CallState::Ended { reason }) => {
                call.reset();
                FromHelper::Ended {
                    reason: end_reason(&reason),
                }
            }
            Engine::OwnIdentity { mri } => {
                call.own = Some(mri);
                return;
            }
            Engine::Roster(entries) => {
                want_video(call, &entries);
                FromHelper::Roster {
                    people: people(&entries, call.own.as_deref()),
                }
            }
            Engine::Camera(on) => FromHelper::Camera { on },
            Engine::VideoStopped(key) => {
                let who = match key {
                    VideoKey::LocalCamera => None,
                    VideoKey::Person(mri) => Some(mri),
                    VideoKey::Screen => Some(wire::SCREEN.to_owned()),
                    VideoKey::LocalScreen => return,
                };
                call.sent.remove(&who);
                FromHelper::VideoStopped { who }
            }
            Engine::ScreenShare(sharer) => {
                let sharing = sharer.is_some();
                if !sharing {
                    call.sent.remove(&Some(wire::SCREEN.to_owned()));
                }
                FromHelper::Sharing {
                    sharing,
                    who: sharer.filter(|who| !who.is_empty()),
                }
            }
            Engine::VideoReady => {
                send_frames(call, frames);
                return;
            }
            _ => return,
        };
        let _ = out.send(news);
    }

    /// The roster as the app shows it: everyone but us.
    fn people(entries: &[RosterEntry], own: Option<&str>) -> Vec<WirePerson> {
        entries
            .iter()
            .filter(|entry| Some(entry.mri.as_str()) != own)
            .map(|entry| WirePerson {
                mri: entry.mri.clone(),
                name: entry.display_name.clone(),
                waiting: entry.in_lobby,
                muted: entry.muted,
                video: entry.has_video,
            })
            .collect()
    }

    /// Asks the engine for the pictures of everyone whose camera is on: one
    /// large picture when there is one, small ones when there are several.
    fn want_video(call: &mut Call, entries: &[RosterEntry]) {
        let showing: Vec<&RosterEntry> = entries
            .iter()
            .filter(|entry| entry.has_video && Some(entry.mri.as_str()) != call.own.as_deref())
            .collect();
        let detail = if showing.len() > 1 {
            TileDetail::Small
        } else {
            TileDetail::Stage
        };
        let wants: Vec<VideoWant> = showing
            .into_iter()
            .map(|entry| VideoWant {
                mri: entry.mri.clone(),
                detail,
            })
            .collect();
        if wants == call.wants {
            return;
        }
        if let Some(handle) = &call.handle {
            let _ = handle
                .commands
                .send(CallCommand::SetVideoWants(wants.clone()));
        }
        call.wants = wants;
    }

    /// Hands the app the newest picture of each video, at most one per
    /// [`FRAME_GAP`].
    fn send_frames(call: &mut Call, frames: Option<&mpsc::Sender<Vec<u8>>>) {
        let Some(handle) = &call.handle else { return };
        let pictures = handle.video.drain();
        let Some(frames) = frames else { return };
        let now = Instant::now();
        for (key, picture) in pictures {
            let (who, gap) = match key {
                VideoKey::LocalCamera => (None, FRAME_GAP),
                VideoKey::Person(mri) => (Some(mri), FRAME_GAP),
                VideoKey::Screen => (Some(wire::SCREEN.to_owned()), SCREEN_GAP),
                VideoKey::LocalScreen => continue,
            };
            if call
                .sent
                .get(&who)
                .is_some_and(|last| now.duration_since(*last) < gap)
            {
                continue;
            }
            // The app refuses a frame past this, and would stop reading.
            if picture.bgra.len() > wire::MAX_FRAME_BYTES {
                continue;
            }
            let frame = Frame {
                who: who.clone(),
                width: picture.width,
                height: picture.height,
                bgra: picture.bgra.clone(),
            };
            // A full queue means the app is behind: this picture goes.
            if frames.try_send(wire::encode_frame(&frame)).is_ok() {
                call.sent.insert(who, now);
            }
        }
    }

    fn end_kind(kind: &EndKind) -> WireEnd {
        match kind {
            EndKind::Cancelled => WireEnd::Cancelled,
            EndKind::Declined => WireEnd::Declined,
            EndKind::NoAnswer => WireEnd::NoAnswer,
            EndKind::Unavailable => WireEnd::Unavailable,
            EndKind::AnsweredElsewhere => WireEnd::AnsweredElsewhere,
            EndKind::MediaError => WireEnd::MediaError,
            _ => WireEnd::Remote,
        }
    }

    fn end_reason(reason: &EndReason) -> WireEnd {
        match reason {
            EndReason::LocalHangup => WireEnd::Hangup,
            EndReason::Cancelled => WireEnd::Cancelled,
            EndReason::Remote(kind) => end_kind(kind),
            EndReason::Dropped => WireEnd::Dropped,
            EndReason::Failed(reason) => {
                log::warn!("parley-hub-calls: the call failed: {reason}");
                WireEnd::Failed
            }
        }
    }
}
