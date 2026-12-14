//! Microsoft Teams calls. rusty-teams' call engine places and answers them
//! over Teams' own signalling and carries the sound over WebRTC; nothing of
//! the protocol is ours. The engine runs in the `parley-hub-calls` helper,
//! a process of its own, because its libwebrtc carries BoringSSL, whose
//! symbols clash with the OpenSSL that encrypts the archive.
//!
//! This side starts the helper beside a signed-in Teams account, lends it the
//! account's web view (the engine's tokens come from there, as the chats'
//! do), and turns what it reports into the [`CallUpdate`]s a WhatsApp call
//! sends, so the window draws a Teams call on the same call screen: calling,
//! ringing, the timer, mute, the camera, hang up, and a ringing call to
//! answer, for one person or a group chat's members.
//!
//! Pictures come over a named pipe of their own (`teams_call_wire::Frame`),
//! opened here before the helper starts, and reach the window as the same
//! `Event::CallVideo` frames a WhatsApp call's do. Windows only, as Teams
//! sign-in is.

use std::collections::HashMap;
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use teams_session::{App, TabControl, Transport};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::sync::mpsc;

use crate::calls::{CallOutcome, CallPhase, CallUpdate, GroupCall, Participant};
use crate::model::CallDirection;
use crate::teams_call_wire::{
    self as wire, Ask, FromHelper, ToHelper, WireCallee, WireEnd, WireError, WirePerson, WireResult,
};

/// What the worker asks of the call engine.
#[derive(Debug)]
pub(super) enum CallOut {
    /// Calls the people of a chat, by id and name, under the generation the
    /// window drew the call with. A group chat's call goes out with its
    /// members, which the session fills in when `callees` is empty.
    Place {
        chat: String,
        callees: Vec<(String, String)>,
        video: bool,
        group: bool,
        generation: u64,
    },
    /// Joins the meeting of a meeting chat, if someone has started it, under
    /// the generation the window drew the call with.
    Join {
        chat: String,
        video: bool,
        generation: u64,
    },
    Answer,
    Decline,
    Hangup,
    Mute(bool),
    Camera(bool),
}

/// What the call engine tells the worker.
#[derive(Debug)]
pub enum CallIn {
    /// The call as the window should draw it now.
    Update(CallUpdate),
    /// A call that is over, for the call history.
    Finished {
        update: CallUpdate,
        began: i64,
        group: bool,
    },
    /// A picture of the call: ours (`local`) or someone's, by id on a group
    /// call (`from`), as `Event::CallVideo` carries it.
    Video {
        local: Option<Arc<egui::ColorImage>>,
        remote: Option<Arc<egui::ColorImage>>,
        from: Option<String>,
    },
    /// People the call named, by id and name, so their tiles are named.
    People(Vec<(String, String)>),
    /// The meeting asked to join has not been started.
    NotRunning,
    /// Someone shares their screen on the call (by id, when the call
    /// service names them), or no one does any more.
    Sharing { sharing: bool, who: Option<String> },
    /// The newest picture of the shared screen.
    Screen(Arc<egui::ColorImage>),
}

/// The helper's file name, beside Parley Hub's own.
const HELPER: &str = "parley-hub-calls.exe";

/// How long to wait before starting the helper again, step by step.
const RETRY: [Duration; 4] = [
    Duration::from_secs(10),
    Duration::from_secs(30),
    Duration::from_secs(120),
    Duration::from_secs(600),
];

/// Keeps a console window from opening for the helper.
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// Pictures read off the video pipe and not yet drawn; past these the newest
/// are dropped, so the window never falls behind the call.
const FRAMES_QUEUED: usize = 4;

/// The call on screen.
struct Live {
    update: CallUpdate,
    /// When it began, for the history.
    began: i64,
    group: bool,
    /// Whether our side of the call is up; a group call shows as active
    /// only once someone else has joined too.
    connected: bool,
}

/// A picture off the video pipe: ours (`who` `None`) or a person's.
struct Picture {
    who: Option<String>,
    image: Arc<egui::ColorImage>,
}

/// Why the helper stopped serving.
enum Stop {
    /// The account's session is over.
    Closed,
    /// The helper could not start or went away; `served` when its engine had
    /// been up.
    Lost { served: bool },
}

/// Runs the calls helper for one signed-in Teams session until `calls` ends,
/// starting it again with a growing pause when it fails.
pub(super) async fn run(
    transport: Arc<dyn Transport>,
    my_guid: String,
    report: impl Fn(CallIn) + Send + 'static,
    mut calls: mpsc::UnboundedReceiver<CallOut>,
) {
    let mut failures = 0usize;
    loop {
        match serve(&transport, &my_guid, &report, &mut calls).await {
            Stop::Closed => return,
            Stop::Lost { served: true } => failures = 0,
            Stop::Lost { served: false } => {}
        }
        let delay = RETRY[failures.min(RETRY.len() - 1)];
        failures += 1;
        // Calls placed meanwhile fail at once instead of waiting.
        let wait = tokio::time::sleep(delay);
        tokio::pin!(wait);
        loop {
            tokio::select! {
                () = &mut wait => break,
                request = calls.recv() => match request {
                    None => return,
                    Some(
                        CallOut::Place { chat, generation, video, .. }
                        | CallOut::Join { chat, generation, video },
                    ) => {
                        report(CallIn::Update(
                            CallUpdate::placing(generation, chat, video).not_placed(),
                        ));
                    }
                    Some(_) => {}
                }
            }
        }
    }
}

/// Starts the helper and serves it until it or the session ends.
async fn serve(
    transport: &Arc<dyn Transport>,
    my_guid: &str,
    report: &impl Fn(CallIn),
    calls: &mut mpsc::UnboundedReceiver<CallOut>,
) -> Stop {
    let helper = match std::env::current_exe() {
        Ok(exe) => exe.with_file_name(HELPER),
        Err(error) => {
            log::warn!("teams calls: no path to the helper: {error}");
            return Stop::Lost { served: false };
        }
    };
    let mut command = tokio::process::Command::new(&helper);
    if !transport.supports_cdp() {
        command.arg("--no-cdp");
    }
    let (pictures, mut pictured) = mpsc::channel::<Picture>(FRAMES_QUEUED);
    let video = match video_pipe(pictures) {
        Ok((name, reader)) => {
            command.arg("--video-pipe").arg(name);
            Some(reader)
        }
        Err(error) => {
            log::warn!("teams calls: no video pipe, calls go without pictures: {error}");
            None
        }
    };
    // The pipe's reader goes with the helper.
    let _video = video.map(AbortOnDrop);
    command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .creation_flags(CREATE_NO_WINDOW);
    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(error) => {
            log::warn!("teams calls: the helper did not start: {error}");
            return Stop::Lost { served: false };
        }
    };
    let (Some(stdin), Some(stdout), Some(stderr)) =
        (child.stdin.take(), child.stdout.take(), child.stderr.take())
    else {
        return Stop::Lost { served: false };
    };
    let (to_helper, mut outgoing) = mpsc::unbounded_channel::<ToHelper>();
    tokio::spawn(async move {
        let mut stdin = stdin;
        while let Some(message) = outgoing.recv().await {
            let mut line = wire::encode(&message);
            line.push('\n');
            if stdin.write_all(line.as_bytes()).await.is_err() || stdin.flush().await.is_err() {
                break;
            }
        }
    });
    tokio::spawn(async move {
        let mut lines = BufReader::new(stderr).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            if line.starts_with("ERROR") || line.starts_with("WARN") {
                log::warn!("teams calls helper: {line}");
            } else {
                log::debug!("teams calls helper: {line}");
            }
        }
    });
    let tabs: Arc<Mutex<HashMap<u64, TabControl>>> = Arc::default();
    let mut lines = BufReader::new(stdout).lines();
    let mut ready = false;
    let mut live: Option<Live> = None;
    let send = |message: ToHelper| {
        let _ = to_helper.send(message);
    };
    loop {
        tokio::select! {
            request = calls.recv() => {
                let Some(request) = request else {
                    send(ToHelper::Hangup);
                    return Stop::Closed;
                };
                handle_request(ready, &mut live, request, &send, report);
            }
            Some(picture) = pictured.recv() => show_picture(&mut live, picture, report),
            line = lines.next_line() => {
                let Ok(Some(line)) = line else { break };
                let Some(news) = wire::decode::<FromHelper>(&line) else { continue };
                match news {
                    FromHelper::Ask { id, ask } => {
                        tokio::spawn(answer(
                            transport.clone(),
                            tabs.clone(),
                            to_helper.clone(),
                            id,
                            ask,
                        ));
                    }
                    FromHelper::CloseTab { tab } => {
                        tabs.lock().expect("tabs lock").remove(&tab);
                    }
                    FromHelper::Hold { held } => transport.hold(App::Teams, held),
                    FromHelper::Ready => {
                        log::info!("teams calls: the call engine is ready");
                        ready = true;
                    }
                    FromHelper::EngineFailed { reason } => {
                        log::warn!("teams calls: the call engine did not start: {reason}");
                    }
                    news => apply(&mut live, news, my_guid, report),
                }
            }
        }
    }
    // The helper is gone, and the call with it.
    let lost = if live
        .as_ref()
        .is_some_and(|call| call.update.started.is_some())
    {
        CallOutcome::ConnectionLost
    } else {
        CallOutcome::Failed
    };
    finish(&mut live, Some(lost), report);
    let _ = child.kill().await;
    log::warn!("teams calls: the helper stopped");
    Stop::Lost { served: ready }
}

/// Aborts a task when dropped.
struct AbortOnDrop(tokio::task::JoinHandle<()>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// Opens a named pipe for the helper's pictures, under a name no one can
/// guess, and reads frames off it into `pictures` once the helper connects.
fn video_pipe(
    pictures: mpsc::Sender<Picture>,
) -> std::io::Result<(String, tokio::task::JoinHandle<()>)> {
    use tokio::net::windows::named_pipe::ServerOptions;
    let name = format!(
        r"\\.\pipe\parley-hub-calls-{}-{:016x}",
        std::process::id(),
        rand::random::<u64>()
    );
    let mut server = ServerOptions::new()
        .first_pipe_instance(true)
        .reject_remote_clients(true)
        .access_outbound(false)
        .create(&name)?;
    let reader = tokio::spawn(async move {
        if server.connect().await.is_err() {
            return;
        }
        while let Some(frame) = read_frame(&mut server).await {
            let image = Arc::new(color_image(frame.width, frame.height, frame.bgra));
            let picture = Picture {
                who: frame.who,
                image,
            };
            // A full queue means the window is behind: this picture goes.
            if let Err(mpsc::error::TrySendError::Closed(_)) = pictures.try_send(picture) {
                return;
            }
        }
    });
    Ok((name, reader))
}

/// Reads one frame off the video pipe; `None` once it closes or carries
/// something that is no frame.
async fn read_frame(pipe: &mut (impl tokio::io::AsyncRead + Unpin)) -> Option<wire::Frame> {
    use tokio::io::AsyncReadExt;
    let mut header = [0u8; wire::FRAME_HEADER];
    pipe.read_exact(&mut header).await.ok()?;
    let (who, width, height, pixels) = wire::frame_header(&header)?;
    let mut name = vec![0u8; who];
    pipe.read_exact(&mut name).await.ok()?;
    let mut bgra = vec![0u8; pixels];
    pipe.read_exact(&mut bgra).await.ok()?;
    let who = (who > 0).then(|| String::from_utf8(name).ok()).flatten();
    Some(wire::Frame {
        who,
        width,
        height,
        bgra,
    })
}

/// A BGRA picture as egui draws it.
fn color_image(width: u32, height: u32, mut pixels: Vec<u8>) -> egui::ColorImage {
    for pixel in pixels.as_chunks_mut::<4>().0 {
        pixel.swap(0, 2);
    }
    egui::ColorImage::from_rgba_unmultiplied([width as usize, height as usize], &pixels)
}

/// Hands the window a picture of the call on screen, and turns a person's
/// tile from their photo to their picture at their first.
fn show_picture(live: &mut Option<Live>, picture: Picture, report: &impl Fn(CallIn)) {
    let Some(call) = live.as_mut() else { return };
    if picture.who.as_deref() == Some(wire::SCREEN) {
        report(CallIn::Screen(picture.image));
        return;
    }
    let Some(who) = picture.who else {
        report(CallIn::Video {
            local: Some(picture.image),
            remote: None,
            from: None,
        });
        return;
    };
    let before = call.update.clone();
    let from = match call.update.group.as_mut() {
        Some(group) => {
            if let Some(person) = group
                .participants
                .iter_mut()
                .find(|person| person.id == who)
            {
                person.video = true;
            }
            Some(who)
        }
        None => {
            call.update.remote_video = true;
            call.update.video = true;
            None
        }
    };
    if call.update != before {
        report(CallIn::Update(call.update.clone()));
    }
    report(CallIn::Video {
        local: None,
        remote: Some(picture.image),
        from,
    });
}

/// Answers one of the helper's questions from the account's web view.
async fn answer(
    transport: Arc<dyn Transport>,
    tabs: Arc<Mutex<HashMap<u64, TabControl>>>,
    to_helper: mpsc::UnboundedSender<ToHelper>,
    id: u64,
    ask: Ask,
) {
    let outcome = match ask {
        Ask::Check => transport.check().await.map(|()| Value::Null),
        Ask::Wake => transport.wake(App::Teams).await.map(|()| Value::Null),
        Ask::Diagnose => transport.diagnose().await.map(|diagnosis| {
            json!({
                "login_pending": diagnosis.login_pending,
                "app_tab_open": diagnosis.app_tab_open,
            })
        }),
        Ask::Open { tab, with_events } => match transport.open(App::Teams, with_events).await {
            Ok(Some((control, events))) => {
                tabs.lock().expect("tabs lock").insert(tab, control);
                if let Some(mut events) = events {
                    let to_helper = to_helper.clone();
                    tokio::spawn(async move {
                        while let Some(event) = events.recv().await {
                            let event = ToHelper::TabEvent {
                                tab,
                                method: event.method,
                                params: event.params,
                            };
                            if to_helper.send(event).is_err() {
                                return;
                            }
                        }
                        let _ = to_helper.send(ToHelper::TabClosed { tab });
                    });
                }
                Ok(Value::Bool(true))
            }
            Ok(None) => Ok(Value::Bool(false)),
            Err(error) => Err(error),
        },
        Ask::TabCall {
            tab,
            method,
            params,
        } => {
            let control = tabs.lock().expect("tabs lock").get(&tab).cloned();
            match control {
                Some(control) => control.call(&method, params).await,
                None => Err(teams_session::Error::Cdp("the tab is closed".into())),
            }
        }
    };
    let result = match outcome {
        Ok(value) => WireResult::Ok { value },
        Err(error) => WireResult::Err {
            error: wire_error(error),
        },
    };
    let _ = to_helper.send(ToHelper::Reply { id, result });
}

fn wire_error(error: teams_session::Error) -> WireError {
    match error {
        teams_session::Error::NoAppTab => WireError::NoAppTab,
        teams_session::Error::LoginRequired(detail) => WireError::LoginRequired { detail },
        teams_session::Error::NoFreshToken { scope, detail } => {
            WireError::NoFreshToken { scope, detail }
        }
        teams_session::Error::WriteInterrupted(detail) => WireError::WriteInterrupted { detail },
        other => WireError::Other {
            detail: other.to_string(),
        },
    }
}

/// Takes one of the worker's requests about the call on screen.
fn handle_request(
    ready: bool,
    live: &mut Option<Live>,
    request: CallOut,
    send: &impl Fn(ToHelper),
    report: &impl Fn(CallIn),
) {
    match request {
        CallOut::Place {
            chat,
            callees,
            video,
            group,
            generation,
        } => {
            let mut update = CallUpdate::placing(generation, chat.clone(), video);
            if !ready || live.is_some() || callees.is_empty() {
                report(CallIn::Update(update.not_placed()));
                return;
            }
            if group {
                update.group = Some(GroupCall::default());
            }
            report(CallIn::People(callees.clone()));
            send(ToHelper::Place {
                chat,
                callees: callees
                    .into_iter()
                    .map(|(mri, name)| WireCallee { mri, name })
                    .collect(),
                video,
            });
            update.phase = CallPhase::Dialing;
            update.camera_on = video;
            report(CallIn::Update(update.clone()));
            *live = Some(Live {
                update,
                began: crate::util::now(),
                group,
                connected: false,
            });
        }
        CallOut::Join {
            chat,
            video,
            generation,
        } => {
            let mut update = CallUpdate::placing(generation, chat.clone(), video);
            if !ready || live.is_some() {
                report(CallIn::Update(update.not_placed()));
                return;
            }
            send(ToHelper::Join { chat, video });
            // A meeting is a group call that reads Connecting until we are in
            // and someone else is too.
            update.group = Some(GroupCall::default());
            update.camera_on = video;
            report(CallIn::Update(update.clone()));
            *live = Some(Live {
                update,
                began: crate::util::now(),
                group: true,
                connected: false,
            });
        }
        CallOut::Answer => {
            let Some(call) = live.as_mut() else { return };
            if call.update.phase != CallPhase::Incoming {
                return;
            }
            call.update.phase = CallPhase::Accepted;
            call.update.camera_on = call.update.video;
            report(CallIn::Update(call.update.clone()));
            send(ToHelper::Answer {
                video: call.update.video,
            });
        }
        CallOut::Decline => {
            if live
                .as_ref()
                .is_some_and(|call| call.update.phase == CallPhase::Incoming)
            {
                send(ToHelper::Decline);
                finish(live, Some(CallOutcome::Declined), report);
            }
        }
        CallOut::Hangup => {
            let Some(call) = live.as_ref() else { return };
            let outcome = if call.update.phase == CallPhase::Incoming {
                send(ToHelper::Decline);
                CallOutcome::Declined
            } else {
                send(ToHelper::Hangup);
                if call.update.started.is_some() {
                    CallOutcome::Answered
                } else {
                    CallOutcome::NoAnswer
                }
            };
            finish(live, Some(outcome), report);
        }
        CallOut::Mute(muted) => {
            let Some(call) = live.as_mut() else { return };
            send(ToHelper::Mute { muted });
            call.update.muted = muted;
            report(CallIn::Update(call.update.clone()));
        }
        CallOut::Camera(on) => {
            let Some(call) = live.as_mut() else { return };
            send(ToHelper::Camera { on });
            call.update.camera_on = on;
            call.update.video |= on;
            report(CallIn::Update(call.update.clone()));
        }
    }
}

/// Applies what the helper reports to the call on screen.
fn apply(live: &mut Option<Live>, news: FromHelper, my_guid: &str, report: &impl Fn(CallIn)) {
    if let FromHelper::Incoming {
        caller_mri,
        caller_name,
        thread_id,
        is_group,
        video,
    } = news
    {
        if live.is_some() {
            // Busy here: it keeps ringing on the person's other devices.
            return;
        }
        let caller_guid = caller_mri.strip_prefix("8:orgid:").unwrap_or(&caller_mri);
        let (chat, group) = match thread_id {
            Some(thread) if is_group => (thread, true),
            _ => (super::teams::one_to_one_id(my_guid, caller_guid), false),
        };
        let mut update = CallUpdate::placing(crate::calls::next_generation(), chat, video);
        update.direction = CallDirection::Incoming;
        update.phase = CallPhase::Incoming;
        if group {
            update.group = Some(GroupCall {
                caller: Some(caller_mri.clone()),
                ..GroupCall::default()
            });
        }
        if !caller_name.is_empty() {
            report(CallIn::People(vec![(caller_mri, caller_name)]));
        }
        report(CallIn::Update(update.clone()));
        *live = Some(Live {
            update,
            began: crate::util::now(),
            group,
            connected: false,
        });
        return;
    }
    let Some(call) = live.as_mut() else { return };
    let before = call.update.clone();
    match news {
        FromHelper::Progress { ringing: false } => call.update.phase = CallPhase::Dialing,
        FromHelper::Progress { ringing: true } => call.update.phase = CallPhase::Ringing,
        FromHelper::Muted { muted } => call.update.muted = muted,
        FromHelper::Connecting => {
            if call.update.direction == CallDirection::Outgoing
                && call.update.phase != CallPhase::Ringing
            {
                call.update.phase = CallPhase::Dialing;
            }
        }
        FromHelper::Connected => {
            call.connected = true;
            go_active(call);
        }
        FromHelper::Roster { people } => {
            take_roster(call, &people, report);
            go_active(call);
        }
        FromHelper::Camera { on } => {
            call.update.camera_on = on;
            call.update.video |= on;
        }
        FromHelper::Sharing { sharing, who } => {
            report(CallIn::Sharing { sharing, who });
            return;
        }
        FromHelper::VideoStopped { who: Some(who) } if who == wire::SCREEN => {
            report(CallIn::Sharing {
                sharing: false,
                who: None,
            });
            return;
        }
        FromHelper::VideoStopped { who: Some(who) } => match call.update.group.as_mut() {
            Some(group) => {
                if let Some(person) = group
                    .participants
                    .iter_mut()
                    .find(|person| person.id == who)
                {
                    person.video = false;
                }
            }
            None => call.update.remote_video = false,
        },
        FromHelper::Ended { reason } => {
            let outcome = outcome_of(reason, call.update.started.is_some());
            finish(live, Some(outcome), report);
            return;
        }
        FromHelper::Gone => {
            finish(live, None, report);
            return;
        }
        FromHelper::NotRunning => {
            // Nothing happened: the call is not filed, only said.
            if let Some(call) = live.take() {
                report(CallIn::Update(call.update.not_placed()));
            }
            report(CallIn::NotRunning);
            return;
        }
        FromHelper::RingEnded { kind } => {
            if call.update.phase == CallPhase::Incoming {
                let outcome = match kind {
                    WireEnd::AnsweredElsewhere => CallOutcome::AnsweredElsewhere,
                    WireEnd::Declined => CallOutcome::DeclinedElsewhere,
                    _ => CallOutcome::Missed,
                };
                finish(live, Some(outcome), report);
            }
            return;
        }
        FromHelper::AnswerFailed => {
            finish(live, Some(CallOutcome::AnsweredElsewhere), report);
            return;
        }
        _ => {}
    }
    if call.update != before {
        report(CallIn::Update(call.update.clone()));
    }
}

/// Shows the call as up once our side is, and on a group call once someone
/// else has joined too: until then a group call reads Calling.
fn go_active(call: &mut Live) {
    let others = call
        .update
        .group
        .as_ref()
        .is_none_or(|group| group.joined().next().is_some());
    if call.connected && others && call.update.phase != CallPhase::Active {
        call.update.phase = CallPhase::Active;
        call.update.started.get_or_insert_with(Instant::now);
    }
}

/// Takes the call service's roster: a group call's tiles, and the peer's
/// camera on a one-to-one call.
fn take_roster(call: &mut Live, people: &[WirePerson], report: &impl Fn(CallIn)) {
    let named: Vec<(String, String)> = people
        .iter()
        .filter(|person| !person.name.is_empty())
        .map(|person| (person.mri.clone(), person.name.clone()))
        .collect();
    if !named.is_empty() {
        report(CallIn::People(named));
    }
    match call.update.group.as_mut() {
        Some(group) => {
            group.participants = people
                .iter()
                .map(|person| Participant {
                    id: person.mri.clone(),
                    joined: !person.waiting,
                    // Their tile shows their picture once it arrives.
                    video: person.video
                        && group
                            .participants
                            .iter()
                            .any(|known| known.id == person.mri && known.video),
                })
                .collect();
        }
        None => {
            if people.iter().all(|person| !person.video) {
                call.update.remote_video = false;
            }
        }
    }
}

/// How a call that ended for `reason` is told and filed.
fn outcome_of(reason: WireEnd, was_up: bool) -> CallOutcome {
    match reason {
        WireEnd::Hangup | WireEnd::Cancelled | WireEnd::Remote if was_up => CallOutcome::Answered,
        WireEnd::Hangup | WireEnd::Cancelled | WireEnd::Remote => CallOutcome::NoAnswer,
        WireEnd::Declined => CallOutcome::Declined,
        WireEnd::NoAnswer | WireEnd::Unavailable => CallOutcome::NoAnswer,
        WireEnd::AnsweredElsewhere => CallOutcome::AnsweredElsewhere,
        WireEnd::Dropped if was_up => CallOutcome::ConnectionLost,
        WireEnd::MediaError | WireEnd::Dropped | WireEnd::Failed => CallOutcome::Failed,
    }
}

/// Ends the call on screen with `outcome` (worked out from whether it was up
/// when `None`) and files it.
fn finish(live: &mut Option<Live>, outcome: Option<CallOutcome>, report: &impl Fn(CallIn)) {
    let Some(mut call) = live.take() else { return };
    let was_up = call.update.started.is_some();
    let outcome = outcome.unwrap_or(if was_up {
        CallOutcome::Answered
    } else {
        CallOutcome::Failed
    });
    call.update.phase = if was_up || outcome != CallOutcome::Failed {
        CallPhase::Ended
    } else {
        CallPhase::Failed
    };
    call.update.outcome = Some(outcome);
    report(CallIn::Update(call.update.clone()));
    report(CallIn::Finished {
        update: call.update,
        began: call.began,
        group: call.group,
    });
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;

    use super::*;

    /// What the worker and the helper were told.
    #[derive(Default)]
    struct Seen {
        reported: RefCell<Vec<CallIn>>,
        sent: RefCell<Vec<ToHelper>>,
    }

    impl Seen {
        fn report(&self) -> impl Fn(CallIn) + '_ {
            |news| self.reported.borrow_mut().push(news)
        }
        fn send(&self) -> impl Fn(ToHelper) + '_ {
            |message| self.sent.borrow_mut().push(message)
        }
        fn phases(&self) -> Vec<CallPhase> {
            self.reported
                .borrow()
                .iter()
                .filter_map(|news| match news {
                    CallIn::Update(update) => Some(update.phase),
                    _ => None,
                })
                .collect()
        }
        fn last(&self) -> Option<CallUpdate> {
            self.reported
                .borrow()
                .iter()
                .rev()
                .find_map(|news| match news {
                    CallIn::Update(update) => Some(update.clone()),
                    _ => None,
                })
        }
        fn filed(&self) -> Vec<CallOutcome> {
            self.reported
                .borrow()
                .iter()
                .filter_map(|news| match news {
                    CallIn::Finished { update, .. } => update.outcome,
                    _ => None,
                })
                .collect()
        }
    }

    fn place(generation: u64) -> CallOut {
        CallOut::Place {
            chat: "19:a_b@unq.gbl.spaces".into(),
            callees: vec![("8:orgid:b".into(), "Bea".into())],
            video: false,
            group: false,
            generation,
        }
    }

    fn ring() -> FromHelper {
        ring_in(None, false)
    }

    fn ring_in(thread_id: Option<&str>, video: bool) -> FromHelper {
        FromHelper::Incoming {
            caller_mri: "8:orgid:b".into(),
            caller_name: "Bea".into(),
            thread_id: thread_id.map(str::to_owned),
            is_group: thread_id.is_some(),
            video,
        }
    }

    fn person(mri: &str, waiting: bool, video: bool) -> WirePerson {
        WirePerson {
            mri: mri.into(),
            name: mri.trim_start_matches("8:orgid:").into(),
            waiting,
            muted: false,
            video,
        }
    }

    fn picture(who: Option<&str>) -> Picture {
        Picture {
            who: who.map(str::to_owned),
            image: Arc::new(egui::ColorImage::filled([2, 2], egui::Color32::BLACK)),
        }
    }

    #[test]
    fn endings_read_as_the_call_history_words_them() {
        assert_eq!(outcome_of(WireEnd::Hangup, true), CallOutcome::Answered);
        assert_eq!(outcome_of(WireEnd::Hangup, false), CallOutcome::NoAnswer);
        assert_eq!(outcome_of(WireEnd::Declined, false), CallOutcome::Declined);
        assert_eq!(outcome_of(WireEnd::Remote, true), CallOutcome::Answered);
        assert_eq!(
            outcome_of(WireEnd::Dropped, true),
            CallOutcome::ConnectionLost
        );
        assert_eq!(outcome_of(WireEnd::Failed, false), CallOutcome::Failed);
    }

    #[test]
    fn a_placed_call_rings_connects_and_is_filed_when_hung_up() {
        let seen = Seen::default();
        let mut live = None;
        handle_request(true, &mut live, place(4), &seen.send(), &seen.report());
        assert!(matches!(
            seen.sent.borrow().as_slice(),
            [ToHelper::Place { callees, video: false, .. }]
                if callees.len() == 1 && callees[0].mri == "8:orgid:b"
        ));
        for news in [
            FromHelper::Progress { ringing: false },
            FromHelper::Progress { ringing: true },
            FromHelper::Connecting,
            FromHelper::Connected,
        ] {
            apply(&mut live, news, "a", &seen.report());
        }
        handle_request(
            true,
            &mut live,
            CallOut::Hangup,
            &seen.send(),
            &seen.report(),
        );
        assert_eq!(
            seen.phases(),
            [
                CallPhase::Dialing,
                CallPhase::Ringing,
                CallPhase::Active,
                CallPhase::Ended
            ]
        );
        assert_eq!(seen.filed(), [CallOutcome::Answered]);
        assert!(matches!(seen.sent.borrow().last(), Some(ToHelper::Hangup)));
        // A voice call stays one while no one turns a camera on.
        assert!(seen.reported.borrow().iter().all(|news| match news {
            CallIn::Update(update) | CallIn::Finished { update, .. } => !update.video,
            _ => true,
        }));
    }

    #[test]
    fn a_call_placed_before_the_engine_is_up_is_not_placed() {
        let seen = Seen::default();
        let mut live = None;
        handle_request(false, &mut live, place(5), &seen.send(), &seen.report());
        assert!(live.is_none());
        assert!(seen.sent.borrow().is_empty());
        assert_eq!(seen.filed(), []);
    }

    fn join(generation: u64) -> CallOut {
        CallOut::Join {
            chat: "19:meeting_x@thread.v2".into(),
            video: false,
            generation,
        }
    }

    #[test]
    fn a_running_meeting_is_joined_and_goes_active_once_someone_else_is_in() {
        let seen = Seen::default();
        let mut live = None;
        handle_request(true, &mut live, join(9), &seen.send(), &seen.report());
        assert!(matches!(
            seen.sent.borrow().as_slice(),
            [ToHelper::Join { chat, video: false }] if chat == "19:meeting_x@thread.v2"
        ));
        assert!(live.as_ref().is_some_and(|call| call.group));
        apply(&mut live, FromHelper::Connected, "a", &seen.report());
        assert_ne!(seen.last().unwrap().phase, CallPhase::Active);
        let roster = FromHelper::Roster {
            people: vec![person("8:orgid:b", false, false)],
        };
        apply(&mut live, roster, "a", &seen.report());
        assert_eq!(seen.last().unwrap().phase, CallPhase::Active);
        handle_request(
            true,
            &mut live,
            CallOut::Hangup,
            &seen.send(),
            &seen.report(),
        );
        assert_eq!(seen.filed(), [CallOutcome::Answered]);
    }

    #[test]
    fn a_shared_screen_reaches_the_window_apart_from_the_tiles() {
        let seen = Seen::default();
        let mut live = None;
        handle_request(true, &mut live, join(12), &seen.send(), &seen.report());
        let sharing = FromHelper::Sharing {
            sharing: true,
            who: Some("8:orgid:b".into()),
        };
        apply(&mut live, sharing, "a", &seen.report());
        show_picture(&mut live, picture(Some(wire::SCREEN)), &seen.report());
        let stopped = FromHelper::VideoStopped {
            who: Some(wire::SCREEN.into()),
        };
        apply(&mut live, stopped, "a", &seen.report());
        let reported = seen.reported.borrow();
        assert!(matches!(
            reported.as_slice(),
            [
                CallIn::Update(_),
                CallIn::Sharing { sharing: true, who: Some(who) },
                CallIn::Screen(_),
                CallIn::Sharing { sharing: false, who: None },
            ] if who == "8:orgid:b"
        ));
        // The screen is no one's tile.
        assert!(
            live.as_ref()
                .and_then(|call| call.update.group.as_ref())
                .is_some_and(|group| group.participants.is_empty())
        );
    }

    #[test]
    fn a_meeting_no_one_started_is_said_and_not_filed() {
        let seen = Seen::default();
        let mut live = None;
        handle_request(true, &mut live, join(10), &seen.send(), &seen.report());
        apply(&mut live, FromHelper::NotRunning, "a", &seen.report());
        assert!(live.is_none());
        assert_eq!(seen.last().unwrap().phase, CallPhase::Failed);
        assert!(
            seen.reported
                .borrow()
                .iter()
                .any(|news| matches!(news, CallIn::NotRunning))
        );
        assert_eq!(seen.filed(), []);
        // Nor is one asked before the engine is up.
        let early = Seen::default();
        handle_request(false, &mut live, join(11), &early.send(), &early.report());
        assert!(early.sent.borrow().is_empty());
        assert_eq!(early.last().unwrap().phase, CallPhase::Failed);
    }

    #[test]
    fn a_ringing_call_lands_in_the_one_to_one_chat_and_can_be_answered() {
        let seen = Seen::default();
        let mut live = None;
        apply(&mut live, ring(), "a", &seen.report());
        let chat = live.as_ref().map(|call| call.update.chat.clone());
        assert_eq!(chat, Some(super::super::teams::one_to_one_id("a", "b")));
        assert_eq!(
            live.as_ref().map(|call| call.update.direction),
            Some(CallDirection::Incoming)
        );
        handle_request(
            true,
            &mut live,
            CallOut::Answer,
            &seen.send(),
            &seen.report(),
        );
        apply(&mut live, FromHelper::Connected, "a", &seen.report());
        assert_eq!(
            seen.phases(),
            [CallPhase::Incoming, CallPhase::Accepted, CallPhase::Active]
        );
        assert!(matches!(
            seen.sent.borrow().as_slice(),
            [ToHelper::Answer { video: false }]
        ));
    }

    #[test]
    fn a_video_call_is_answered_with_the_camera_and_shows_the_peer() {
        let seen = Seen::default();
        let mut live = None;
        let ring = ring_in(None, true);
        apply(&mut live, ring, "a", &seen.report());
        handle_request(
            true,
            &mut live,
            CallOut::Answer,
            &seen.send(),
            &seen.report(),
        );
        assert!(matches!(
            seen.sent.borrow().as_slice(),
            [ToHelper::Answer { video: true }]
        ));
        apply(&mut live, FromHelper::Connected, "a", &seen.report());
        show_picture(&mut live, picture(Some("8:orgid:b")), &seen.report());
        show_picture(&mut live, picture(None), &seen.report());
        let update = seen.last().unwrap();
        assert!(update.video && update.camera_on && update.remote_video);
        let frames: Vec<(bool, bool, Option<String>)> = seen
            .reported
            .borrow()
            .iter()
            .filter_map(|news| match news {
                CallIn::Video {
                    local,
                    remote,
                    from,
                } => Some((local.is_some(), remote.is_some(), from.clone())),
                _ => None,
            })
            .collect();
        // The peer of a one-to-one call is named by no one: the call is theirs.
        assert_eq!(frames, [(false, true, None), (true, false, None)]);
        apply(
            &mut live,
            FromHelper::VideoStopped {
                who: Some("8:orgid:b".into()),
            },
            "a",
            &seen.report(),
        );
        assert!(!seen.last().unwrap().remote_video);
    }

    #[test]
    fn turning_the_camera_on_makes_a_voice_call_a_video_call() {
        let seen = Seen::default();
        let mut live = None;
        handle_request(true, &mut live, place(6), &seen.send(), &seen.report());
        handle_request(
            true,
            &mut live,
            CallOut::Camera(true),
            &seen.send(),
            &seen.report(),
        );
        assert!(matches!(
            seen.sent.borrow().last(),
            Some(ToHelper::Camera { on: true })
        ));
        let update = seen.last().unwrap();
        assert!(update.video && update.camera_on);
    }

    #[test]
    fn a_group_call_reads_calling_until_someone_joins() {
        let seen = Seen::default();
        let mut live = None;
        let place = CallOut::Place {
            chat: "19:group@thread.v2".into(),
            callees: vec![
                ("8:orgid:b".into(), "Bea".into()),
                ("8:orgid:c".into(), "Caio".into()),
            ],
            video: false,
            group: true,
            generation: 9,
        };
        handle_request(true, &mut live, place, &seen.send(), &seen.report());
        assert!(matches!(
            seen.sent.borrow().as_slice(),
            [ToHelper::Place { callees, .. }] if callees.len() == 2
        ));
        apply(&mut live, FromHelper::Connected, "a", &seen.report());
        assert_eq!(seen.last().unwrap().phase, CallPhase::Dialing);
        // Someone waiting in the lobby has not joined.
        let lobby = FromHelper::Roster {
            people: vec![person("8:orgid:b", true, false)],
        };
        apply(&mut live, lobby, "a", &seen.report());
        assert_eq!(seen.last().unwrap().phase, CallPhase::Dialing);
        let joined = FromHelper::Roster {
            people: vec![
                person("8:orgid:b", false, true),
                person("8:orgid:c", true, false),
            ],
        };
        apply(&mut live, joined, "a", &seen.report());
        let update = seen.last().unwrap();
        assert_eq!(update.phase, CallPhase::Active);
        let group = update.group.unwrap();
        assert_eq!(group.joined().count(), 1);
        // A camera that is on shows a picture only once one arrives.
        assert!(!group.participants[0].video);
        show_picture(&mut live, picture(Some("8:orgid:b")), &seen.report());
        let group = seen.last().unwrap().group.unwrap();
        assert!(group.participants[0].video);
        assert!(seen.reported.borrow().iter().any(|news| matches!(
            news,
            CallIn::Video { from: Some(from), .. } if from == "8:orgid:b"
        )));
        handle_request(
            true,
            &mut live,
            CallOut::Hangup,
            &seen.send(),
            &seen.report(),
        );
        assert!(
            seen.reported
                .borrow()
                .iter()
                .any(|news| matches!(news, CallIn::Finished { group: true, .. }))
        );
    }

    #[test]
    fn a_group_ring_files_under_the_group_and_names_who_rang() {
        let seen = Seen::default();
        let mut live = None;
        let ring = ring_in(Some("19:group@thread.v2"), false);
        apply(&mut live, ring, "a", &seen.report());
        let update = seen.last().unwrap();
        assert_eq!(update.chat, "19:group@thread.v2");
        assert_eq!(
            update.group.and_then(|group| group.caller).as_deref(),
            Some("8:orgid:b")
        );
        assert!(seen.reported.borrow().iter().any(|news| matches!(
            news,
            CallIn::People(people) if people == &[("8:orgid:b".to_owned(), "Bea".to_owned())]
        )));
    }

    #[test]
    fn a_frame_off_the_pipe_becomes_an_rgba_picture() {
        let image = color_image(1, 1, vec![10, 20, 30, 255]);
        assert_eq!(
            image.pixels[0],
            egui::Color32::from_rgba_unmultiplied(30, 20, 10, 255)
        );
    }

    #[tokio::test]
    async fn frames_are_read_off_the_pipe_in_order() {
        let mut bytes = Vec::new();
        for who in [None, Some("8:orgid:b".to_owned())] {
            bytes.extend(wire::encode_frame(&wire::Frame {
                who,
                width: 1,
                height: 1,
                bgra: vec![1, 2, 3, 4],
            }));
        }
        // A header that is no frame ends the reading.
        bytes.extend([0xff; wire::FRAME_HEADER]);
        let mut pipe = bytes.as_slice();
        assert_eq!(read_frame(&mut pipe).await.unwrap().who, None);
        assert_eq!(
            read_frame(&mut pipe).await.unwrap().who.as_deref(),
            Some("8:orgid:b")
        );
        assert!(read_frame(&mut pipe).await.is_none());
    }

    #[test]
    fn a_ring_answered_on_another_device_is_filed_so() {
        let seen = Seen::default();
        let mut live = None;
        apply(&mut live, ring(), "a", &seen.report());
        let ended = FromHelper::RingEnded {
            kind: WireEnd::AnsweredElsewhere,
        };
        apply(&mut live, ended, "a", &seen.report());
        assert!(live.is_none());
        assert_eq!(seen.filed(), [CallOutcome::AnsweredElsewhere]);
    }

    #[test]
    fn the_session_errors_the_helper_tells_apart_survive_the_pipe() {
        assert_eq!(
            wire_error(teams_session::Error::NoAppTab),
            WireError::NoAppTab
        );
        assert_eq!(
            wire_error(teams_session::Error::LoginRequired("x".into())),
            WireError::LoginRequired { detail: "x".into() }
        );
        assert!(matches!(
            wire_error(teams_session::Error::Cdp("y".into())),
            WireError::Other { .. }
        ));
    }
}
