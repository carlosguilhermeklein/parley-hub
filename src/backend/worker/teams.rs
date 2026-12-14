//! Microsoft Teams accounts, through rusty-teams' UI-free crates (pinned in
//! Cargo.toml).
//!
//! As with an Openfire/Spark account, the worker keeps its archive and every
//! command that needs no network. A session task signs in through a hidden
//! WebView2 page (Windows only), lists the chats, fetches and sends text, and
//! listens for new messages; what it hears comes back as `Command::TeamsIncoming`.

use std::path::PathBuf;

use super::*;

/// The Teams side of a worker.
#[derive(Debug, Default)]
pub(super) struct State {
    /// Names the running session; reports from an older one are ignored.
    generation: u64,
    out: Option<mpsc::UnboundedSender<Out>>,
    /// Signed out here: the sign-in can only change after Parley Hub restarts.
    signed_out: bool,
}

/// Marks a Teams sign-out, finished by deleting the web view's data at the next start.
const SIGN_OUT_MARKER: &str = "teams-signed-out";
/// Says what signing out of Teams needs.
const SIGNED_OUT: &str = "Signed out of Teams. Close and reopen Parley Hub to sign in again.";

/// A request about the Teams call on screen.
enum TeamsCall {
    Answer,
    Decline,
    Hangup,
    Mute(bool),
    Camera(bool),
}

/// What the worker asks of a session.
#[derive(Debug)]
enum Out {
    /// A request for the call engine.
    #[cfg(windows)]
    Call(super::teams_calls::CallOut),
    /// The newest messages of a chat.
    History {
        chat: ChatId,
    },
    /// `root` makes it a reply in a channel's conversation.
    Send {
        chat: ChatId,
        text: String,
        root: Option<String>,
    },
    React {
        chat: ChatId,
        id: String,
        key: String,
    },
    Edit {
        chat: ChatId,
        id: String,
        text: String,
    },
    Delete {
        chat: ChatId,
        id: String,
    },
    Typing {
        chat: ChatId,
        active: bool,
    },
    /// Files for a chat, the caption going with the first.
    SendFiles {
        chat: ChatId,
        paths: Vec<PathBuf>,
        caption: Option<String>,
    },
    /// A file a message carries, fetched to `path`.
    Download {
        chat: ChatId,
        id: String,
        card: Option<usize>,
        file: TeamsFile,
        path: PathBuf,
    },
    /// `person`'s profile photo, saved at `path` for the avatar `id`.
    Photo {
        id: String,
        person: String,
        path: PathBuf,
    },
    /// People in the directory named like `query`.
    SearchPeople {
        query: String,
    },
    /// The teams, channels and activity feed, read again.
    Panels,
    /// Tells Teams the chat is read up to `through_ms`.
    Read {
        chat: ChatId,
        through_ms: i64,
    },
    End,
}

/// What a session reports to the worker.
#[derive(Debug)]
pub enum Incoming {
    /// The call engine's news.
    #[cfg(windows)]
    Call(super::teams_calls::CallIn),
    Online {
        id: String,
        name: String,
    },
    /// The session ended before signing in.
    Failed(String),
    Chats(Vec<ChatEntry>),
    Messages {
        chat: ChatId,
        messages: Vec<Received>,
        /// Fetched as history rather than heard live: no notifications.
        history: bool,
    },
    Sent {
        chat: ChatId,
        text: String,
        /// The message's id on Teams, or why it was not sent.
        result: Result<String, String>,
    },
    Avatar {
        id: String,
        path: Option<PathBuf>,
    },
    /// A message deleted here.
    Deleted {
        chat: ChatId,
        id: String,
    },
    /// The teams, each with its channels' ids and names.
    Channels(Vec<(String, Vec<(String, String)>)>),
    Activity(Vec<crate::model::TeamsActivity>),
    /// People found in the directory: each one's one-to-one chat, name and e-mail.
    People(Vec<(ChatId, String, Option<String>)>),
    /// A file sent from `path`: its message id on Teams and its caption, or
    /// why it was not sent.
    SentFile {
        chat: ChatId,
        path: PathBuf,
        name: String,
        result: Result<(String, Option<String>), String>,
    },
}

/// A file or picture a Teams message carries.
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct TeamsFile {
    name: String,
    url: String,
    /// A picture in the message itself, kept by Teams rather than in OneDrive.
    image: bool,
}

#[derive(Debug)]
pub struct ChatEntry {
    id: ChatId,
    name: String,
    unread: bool,
    /// When its newest message arrived, in Unix seconds; 0 when Teams does not say.
    last_activity: i64,
}

#[derive(Debug, PartialEq)]
pub struct Received {
    id: String,
    sender: String,
    sender_name: Option<String>,
    timestamp: i64,
    text: String,
    file: Option<TeamsFile>,
    edited: bool,
    /// The post a channel reply answers.
    root: Option<String>,
}

/// The archive meta key holding the file a message carries.
fn file_key(chat: &str, id: &str) -> String {
    format!("teams_file:{chat}:{id}")
}

impl Worker {
    pub(super) fn start_teams(&mut self) {
        self.stop_teams();
        if self.teams.as_ref().is_some_and(|state| state.signed_out) {
            self.set_status(LinkStatus::Failed(SIGNED_OUT.to_owned()));
            return;
        }
        // A sign-out asked for before this start: forget the web view's sign-in.
        let marker = self.dirs.state.join(SIGN_OUT_MARKER);
        if marker.exists() {
            let _ = std::fs::remove_dir_all(self.dirs.state.join("teams-webview"));
            let _ = std::fs::remove_file(&marker);
        }
        let Some(state) = self.teams.as_mut() else {
            return;
        };
        state.generation += 1;
        let (out, requests) = mpsc::unbounded_channel();
        state.out = Some(out);
        let generation = state.generation;
        self.set_status(LinkStatus::Connecting);
        tokio::spawn(session(
            generation,
            self.dirs.state.join("teams-webview"),
            self.commands.clone(),
            requests,
        ));
    }

    pub(super) fn stop_teams(&mut self) {
        if let Some(state) = self.teams.as_mut()
            && let Some(out) = state.out.take()
        {
            let _ = out.send(Out::End);
        }
    }

    fn ask_teams(&self, request: Out) -> bool {
        self.teams
            .as_ref()
            .and_then(|state| state.out.as_ref())
            .is_some_and(|out| out.send(request).is_ok())
    }

    /// Calls the other person of a one-to-one Teams chat, or every other
    /// member of a group chat; in a meeting's chat, joins the meeting. A
    /// channel, or a session not signed in, fails at once on the call screen.
    fn teams_place_call(
        &mut self,
        chat: ChatId,
        video: bool,
        generation: u64,
        cancel: &std::sync::atomic::AtomicBool,
    ) {
        let placing = crate::calls::CallUpdate::placing(generation, chat.clone(), video);
        if cancel.load(std::sync::atomic::Ordering::SeqCst) {
            return;
        }
        if meeting_chat(&chat) {
            #[cfg(windows)]
            let asked = self.ask_teams(Out::Call(super::teams_calls::CallOut::Join {
                chat,
                video,
                generation,
            }));
            #[cfg(not(windows))]
            let asked = false;
            if !asked {
                self.emit(Event::Call(Box::new(placing.not_placed())));
            }
            return;
        }
        let my_guid = self
            .me_pn
            .as_deref()
            .and_then(|me| me.strip_prefix("8:orgid:"))
            .map(str::to_owned);
        let Some(my_guid) = my_guid else {
            self.emit(Event::Call(Box::new(placing.not_placed())));
            return;
        };
        let (callees, group) = match other_in_one_to_one(&chat, &my_guid) {
            Some(person) => {
                let name = self
                    .archive
                    .chat(&chat)
                    .ok()
                    .flatten()
                    .map(|chat| chat.name)
                    .unwrap_or_default();
                (vec![(format!("8:orgid:{person}"), name)], false)
            }
            // The session lists the group's members before it calls them.
            None if group_callable(&chat) => (Vec::new(), true),
            None => {
                self.emit(Event::Error(
                    crate::i18n::gettext(
                        self.locale,
                        "Calling this chat is not available on Teams.",
                    )
                    .into_owned(),
                ));
                self.emit(Event::Call(Box::new(placing.not_placed())));
                return;
            }
        };
        #[cfg(windows)]
        let asked = self.ask_teams(Out::Call(super::teams_calls::CallOut::Place {
            chat,
            callees,
            video,
            group,
            generation,
        }));
        #[cfg(not(windows))]
        let asked = {
            let _ = (callees, group);
            false
        };
        if !asked {
            self.emit(Event::Call(Box::new(placing.not_placed())));
        }
    }

    /// Hands a request about the call on screen to the call engine.
    fn teams_call(&mut self, request: TeamsCall) {
        #[cfg(windows)]
        {
            use super::teams_calls::CallOut;
            self.ask_teams(Out::Call(match request {
                TeamsCall::Answer => CallOut::Answer,
                TeamsCall::Decline => CallOut::Decline,
                TeamsCall::Hangup => CallOut::Hangup,
                TeamsCall::Mute(muted) => CallOut::Mute(muted),
                TeamsCall::Camera(on) => CallOut::Camera(on),
            }));
        }
        #[cfg(not(windows))]
        let _ = request;
    }

    /// Takes the commands a Teams account answers itself; the rest go back
    /// to the worker's own handling.
    pub(super) fn teams_command(&mut self, command: Command) -> Option<Command> {
        match command {
            Command::TeamsIncoming {
                generation,
                incoming,
            } => {
                if self
                    .teams
                    .as_ref()
                    .is_some_and(|state| state.generation == generation)
                {
                    self.teams_incoming(*incoming);
                }
            }
            Command::SendText {
                chat,
                text,
                quoting,
                ..
            } => {
                // In a channel, a reply joins the quoted post's conversation.
                let root = quoting
                    .filter(|_| chat.ends_with("@thread.tacv2"))
                    .map(|quoted| {
                        self.archive
                            .meta(&root_key(&chat, &quoted.id))
                            .ok()
                            .flatten()
                            .unwrap_or(quoted.id)
                    });
                if !self.ask_teams(Out::Send {
                    chat: chat.clone(),
                    text: text.clone(),
                    root,
                }) {
                    self.refuse(chat, None, Unsent::Text(text), Refusal::Offline);
                }
            }
            Command::StartCall {
                chat,
                video,
                generation,
                cancel,
            } => self.teams_place_call(chat, video, generation, &cancel),
            Command::AnswerCall => self.teams_call(TeamsCall::Answer),
            Command::DeclineCall => self.teams_call(TeamsCall::Decline),
            Command::HangupCall => self.teams_call(TeamsCall::Hangup),
            Command::SetCallMuted(muted) => self.teams_call(TeamsCall::Mute(muted)),
            Command::SetCallCamera(on) => self.teams_call(TeamsCall::Camera(on)),
            // The engine picks the system's devices; there is no picking here yet.
            Command::SetCallMicrophone(_)
            | Command::SetCallSpeaker(_)
            | Command::SetCallCameraDevice(_)
            | Command::RefreshCallDevices
            | Command::JoinCallLink { .. } => {}
            Command::LoadChat { chat, before } => {
                if before.is_none() {
                    self.ask_teams(Out::History { chat: chat.clone() });
                }
                return Some(Command::LoadChat { chat, before });
            }
            // Teams is asked for the newest page when a chat opens; there is
            // no phone to ask for more.
            Command::FetchOlder { chat, .. } => self.emit(Event::OlderFetched {
                chat,
                more: false,
                silent: false,
            }),
            Command::MarkRead { chat, .. } => {
                let through = self
                    .archive
                    .messages(&chat, None, 1)
                    .ok()
                    .and_then(|messages| messages.last().map(|message| message.timestamp));
                let _ = self.archive.mark_read(&chat);
                self.emit_chat(&chat);
                if let Some(through) = through {
                    self.ask_teams(Out::Read {
                        chat,
                        through_ms: through.saturating_mul(1000),
                    });
                }
            }
            Command::SendFiles {
                chat,
                paths,
                caption,
                ..
            } => {
                if !self.ask_teams(Out::SendFiles {
                    chat: chat.clone(),
                    paths,
                    caption,
                }) {
                    self.refuse(chat, None, Unsent::Text(String::new()), Refusal::Offline);
                }
            }
            Command::SendImage {
                chat,
                width,
                height,
                rgba,
                caption,
                ..
            } => {
                // A pasted picture goes up as a PNG file.
                let dir = self.dirs.media_cache_dir();
                let path = dir.join(format!("pasted-{}.png", crate::util::now()));
                let saved = std::fs::create_dir_all(&dir)
                    .map_err(|error| error.to_string())
                    .and_then(|()| {
                        image::RgbaImage::from_raw(width, height, rgba)
                            .ok_or_else(|| "the pasted picture is damaged".to_owned())?
                            .save(&path)
                            .map_err(|error| error.to_string())
                    });
                match saved {
                    Ok(()) => {
                        self.ask_teams(Out::SendFiles {
                            chat,
                            paths: vec![path],
                            caption,
                        });
                    }
                    Err(error) => self.emit(Event::Error(
                        crate::i18n::gettext(self.locale, "Not sent: {error}")
                            .replace("{error}", &error),
                    )),
                }
            }
            Command::Download {
                manual,
                card,
                chat,
                message,
            } => {
                let file: Option<TeamsFile> = self
                    .archive
                    .meta(&file_key(&chat, &message))
                    .ok()
                    .flatten()
                    .and_then(|json| serde_json::from_str(&json).ok());
                let Some(file) = file else {
                    return Some(Command::Download {
                        manual,
                        card,
                        chat,
                        message,
                    });
                };
                let path = self
                    .dirs
                    .media_cache_dir()
                    .join(format!("{message}-{}", super::xmpp::safe_name(&file.name)));
                self.ask_teams(Out::Download {
                    chat,
                    id: message,
                    card,
                    file,
                    path,
                });
            }
            Command::SearchPeople { query } => {
                self.ask_teams(Out::SearchPeople { query });
            }
            Command::TeamsPanels => {
                self.ask_teams(Out::Panels);
            }
            Command::FetchAvatar { id, full, .. } => {
                let path = self.avatar_file(&id, full);
                // A one-to-one chat shows the other person's photo.
                let me = self.me();
                let person = other_in_one_to_one(&id, me.strip_prefix("8:orgid:").unwrap_or(&me))
                    .map_or_else(|| id.clone(), |guid| format!("8:orgid:{guid}"));
                if !self.ask_teams(Out::Photo {
                    id: id.clone(),
                    person,
                    path,
                }) {
                    self.emit(Event::Avatar {
                        id,
                        full,
                        path: None,
                    });
                }
            }
            Command::Reconnect | Command::Relink => self.start_teams(),
            Command::React {
                chat,
                message,
                emoji,
            } => match reaction_key(&emoji) {
                Some(key) => {
                    self.ask_teams(Out::React {
                        chat,
                        id: message,
                        key: key.to_owned(),
                    });
                }
                None if emoji.is_empty() => {}
                None => self.emit(Event::Error(
                    crate::i18n::gettext(
                        self.locale,
                        "Teams takes 👍 ❤️ 😂 😮 😢 and 😡 as reactions.",
                    )
                    .into_owned(),
                )),
            },
            Command::EditText { chat, id, text, .. } => {
                self.ask_teams(Out::Edit { chat, id, text });
            }
            Command::Revoke { chat, id } => {
                self.ask_teams(Out::Delete { chat, id });
            }
            Command::Composing { chat, composing } => {
                self.ask_teams(Out::Typing {
                    chat,
                    active: composing,
                });
            }
            Command::ForwardLimit {
                from_chat,
                messages,
            } => self.emit(Event::ForwardLimit {
                from_chat,
                messages,
                limit: crate::model::FORWARD_LIMIT,
            }),
            Command::Forward {
                from_chat,
                messages,
                to_chats,
            } => {
                if to_chats.len() > crate::model::FORWARD_LIMIT {
                    self.emit(Event::Error(
                        crate::i18n::gettext(
                            self.locale,
                            "Messages can be forwarded to up to {limit} chats at once",
                        )
                        .replace("{limit}", &crate::model::FORWARD_LIMIT.to_string()),
                    ));
                } else {
                    let cache = self.dirs.media_cache_dir();
                    for to_chat in to_chats {
                        for message_id in &messages {
                            let Some(row) =
                                self.archive.message(&from_chat, message_id).ok().flatten()
                            else {
                                continue;
                            };
                            if let Some(source) = row
                                .content
                                .media()
                                .and_then(|media| media.path.as_deref())
                                .filter(|path| path.exists())
                            {
                                let name = super::xmpp::forwarded_file_name(&row.content, source);
                                let path = super::xmpp::stage_forwarded_file(&cache, source, &name)
                                    .unwrap_or_else(|_| source.to_path_buf());
                                let caption = super::xmpp::forwarded_caption(&row.content);
                                if !self.ask_teams(Out::SendFiles {
                                    chat: to_chat.clone(),
                                    paths: vec![path],
                                    caption,
                                }) {
                                    self.refuse(
                                        to_chat.clone(),
                                        None,
                                        Unsent::Text(String::new()),
                                        Refusal::Offline,
                                    );
                                }
                            } else if let Some(text) = super::xmpp::forwarded_text(&row)
                                && !self.ask_teams(Out::Send {
                                    chat: to_chat.clone(),
                                    text: text.clone(),
                                    root: None,
                                })
                            {
                                self.refuse(
                                    to_chat.clone(),
                                    None,
                                    Unsent::Text(text),
                                    Refusal::Offline,
                                );
                            }
                        }
                    }
                }
            }
            Command::Unlink => {
                self.stop_teams();
                let _ = std::fs::write(self.dirs.state.join(SIGN_OUT_MARKER), b"");
                if let Some(state) = self.teams.as_mut() {
                    state.signed_out = true;
                }
                self.set_status(LinkStatus::Failed(SIGNED_OUT.to_owned()));
            }
            Command::RemoveAccount => {
                self.stop_teams();
                self.emit(Event::AccountRemoved);
            }
            other => return Some(other),
        }
        None
    }

    fn teams_incoming(&mut self, incoming: Incoming) {
        match incoming {
            #[cfg(windows)]
            Incoming::Call(super::teams_calls::CallIn::Update(update)) => {
                self.emit(Event::Call(Box::new(update)));
            }
            #[cfg(windows)]
            Incoming::Call(super::teams_calls::CallIn::Finished {
                update,
                began,
                group,
            }) => {
                if let Some(status) = update.outcome {
                    self.file_call_entry(super::calls::CallEntry {
                        chat: update.chat.clone(),
                        caller: None,
                        call_id: format!("teams-{began}-{}", update.generation),
                        from_me: update.direction == crate::model::CallDirection::Outgoing,
                        timestamp: began,
                        video: update.video,
                        status,
                        duration: update
                            .started
                            .map_or(0, |started| started.elapsed().as_secs()),
                        group,
                        participants: update
                            .group
                            .as_ref()
                            .map(|call| call.participants.len() as u32 + 1)
                            .filter(|_| group),
                    });
                }
            }
            #[cfg(windows)]
            Incoming::Call(super::teams_calls::CallIn::Video {
                local,
                remote,
                from,
            }) => self.emit(Event::CallVideo {
                local,
                remote,
                from,
            }),
            #[cfg(windows)]
            Incoming::Call(super::teams_calls::CallIn::Sharing { sharing, who }) => {
                self.emit(Event::CallSharing { sharing, who });
            }
            #[cfg(windows)]
            Incoming::Call(super::teams_calls::CallIn::Screen(picture)) => {
                self.emit(Event::CallScreen(picture));
            }
            #[cfg(windows)]
            Incoming::Call(super::teams_calls::CallIn::NotRunning) => {
                self.emit(Event::Error(
                    crate::i18n::gettext(
                        self.locale,
                        "This meeting has not started. Start it in Teams, then join it here.",
                    )
                    .into_owned(),
                ));
            }
            #[cfg(windows)]
            Incoming::Call(super::teams_calls::CallIn::People(people)) => {
                // Named as contacts, so a call's tiles show who is on it.
                let mut added = false;
                for (id, name) in people {
                    if name.is_empty() || self.contacts.contains_key(&id) {
                        continue;
                    }
                    let contact = Contact {
                        id: id.clone(),
                        full_name: Some(name),
                        ..Contact::default()
                    };
                    let _ = self.archive.upsert_contact(&contact);
                    self.contacts.insert(id, contact);
                    added = true;
                }
                if added {
                    self.emit(Event::Contacts(self.contacts.values().cloned().collect()));
                }
            }
            Incoming::Online { id, name } => {
                let _ = self.archive.set_meta("me_pn", &id);
                let _ = self.archive.set_meta("me_name", &name);
                self.me_pn = Some(id);
                self.me_name = Some(name);
                self.emit(self.me_event());
                self.set_status(LinkStatus::Connected);
            }
            Incoming::Failed(reason) => {
                if let Some(state) = self.teams.as_mut() {
                    state.out = None;
                }
                self.set_status(LinkStatus::Failed(reason));
            }
            Incoming::Chats(chats) => {
                for chat in &chats {
                    // A chat is named from the contacts when a message files
                    // it, so each Teams chat is a contact under its own name.
                    let contact = Contact {
                        id: chat.id.clone(),
                        full_name: Some(chat.name.clone()),
                        first_name: None,
                        // An e-mail a search learnt stays, for the next search.
                        push_name: self
                            .contacts
                            .get(&chat.id)
                            .and_then(|known| known.push_name.clone()),
                    };
                    let _ = self.archive.upsert_contact(&contact);
                    self.contacts.insert(contact.id.clone(), contact);
                }
                self.emit(Event::Contacts(self.contacts.values().cloned().collect()));
                for chat in chats {
                    let known = self.archive.chat(&chat.id).ok().flatten().is_some();
                    if self.archive.ensure_chat(&chat.id, &chat.name).is_ok() && known {
                        let _ = self.archive.rename_chat(&chat.id, &chat.name);
                    }
                    // Dated by Teams' last message, so a chat whose history is
                    // not fetched yet still sorts and shows in the list.
                    let _ = self.archive.touch_activity(&chat.id, chat.last_activity);
                    if !chat.unread {
                        let _ = self.archive.mark_read(&chat.id);
                    }
                }
                self.emit_chats();
            }
            Incoming::Messages {
                chat,
                messages,
                history,
            } => {
                let me = self.me();
                let was_syncing = self.syncing;
                // History is not news: it neither notifies nor counts as unread.
                self.syncing = history;
                let unread_before = self
                    .archive
                    .chat(&chat)
                    .ok()
                    .flatten()
                    .map(|row| row.unread);
                for received in messages {
                    let from_me = received.sender == me;
                    let edited = received.edited;
                    if let Some(root) = &received.root {
                        let _ = self.archive.set_meta(&root_key(&chat, &received.id), root);
                    }
                    // A sender is named as a contact, so groups do not show '~Name'.
                    if let Some(name) = &received.sender_name
                        && !from_me
                        && !self.contacts.contains_key(&received.sender)
                    {
                        let contact = Contact {
                            id: received.sender.clone(),
                            full_name: Some(name.clone()),
                            first_name: None,
                            push_name: None,
                        };
                        let _ = self.archive.upsert_contact(&contact);
                        self.contacts.insert(contact.id.clone(), contact);
                    }
                    let content = match &received.file {
                        Some(file) => {
                            if let Ok(json) = serde_json::to_string(file) {
                                let _ =
                                    self.archive.set_meta(&file_key(&chat, &received.id), &json);
                            }
                            let caption =
                                Some(received.text.clone()).filter(|text| !text.is_empty());
                            super::xmpp::file_content(
                                super::xmpp::media(&file.name, 0, None),
                                file.name.clone(),
                                caption,
                            )
                        }
                        None => Content::text(received.text.clone()),
                    };
                    self.store_message(
                        Message {
                            id: received.id,
                            chat: chat.clone(),
                            sender: received.sender,
                            sender_name: received.sender_name,
                            from_me,
                            timestamp: received.timestamp,
                            history_order: None,
                            content,
                            status: if from_me {
                                Delivery::Sent
                            } else {
                                Delivery::None
                            },
                            delivered_at: None,
                            read_at: None,
                            quoted: None,
                            reactions: Vec::new(),
                            edited,
                            mentions: Vec::new(),
                            forwarded: false,
                            thumbnail: None,
                        },
                        None,
                        None,
                    );
                }
                self.syncing = was_syncing;
                if history && unread_before == Some(0) {
                    let _ = self.archive.mark_read(&chat);
                    self.emit_chat(&chat);
                }
            }
            Incoming::Sent { chat, text, result } => match result {
                Ok(id) => self.store_message(
                    Message {
                        id: id.clone(),
                        chat: chat.clone(),
                        sender: self.me(),
                        sender_name: None,
                        from_me: true,
                        timestamp: id
                            .parse::<i64>()
                            .map_or_else(|_| crate::util::now(), |ms| ms / 1000),
                        history_order: None,
                        content: Content::text(text),
                        status: Delivery::Sent,
                        delivered_at: None,
                        read_at: None,
                        quoted: None,
                        reactions: Vec::new(),
                        edited: false,
                        mentions: Vec::new(),
                        forwarded: false,
                        thumbnail: None,
                    },
                    None,
                    None,
                ),
                Err(error) => self.emit(Event::Error(
                    crate::i18n::gettext(self.locale, "Message not sent: {error}")
                        .replace("{error}", &error),
                )),
            },
            Incoming::Avatar { id, path } => self.emit(Event::Avatar {
                id,
                full: false,
                path,
            }),
            Incoming::Channels(teams) => self.emit(Event::TeamsChannels(teams)),
            Incoming::Deleted { chat, id } => {
                if let Ok(Some(mut message)) = self.archive.message(&chat, &id) {
                    message.content = Content::Revoked;
                    self.store_message(message, None, None);
                }
            }
            Incoming::Activity(items) => self.emit(Event::TeamsActivity(items)),
            Incoming::People(people) => {
                for (id, name, mail) in people {
                    // The e-mail rides along so a search by address finds them.
                    let contact = Contact {
                        id,
                        full_name: Some(name),
                        first_name: None,
                        push_name: mail,
                    };
                    let _ = self.archive.upsert_contact(&contact);
                    self.contacts.insert(contact.id.clone(), contact);
                }
                self.emit(Event::Contacts(self.contacts.values().cloned().collect()));
            }
            Incoming::SentFile {
                chat,
                path,
                name,
                result,
            } => match result {
                Ok((id, caption)) => {
                    let size = std::fs::metadata(&path).map(|meta| meta.len()).unwrap_or(0);
                    let content = super::xmpp::file_content(
                        super::xmpp::media(&name, size, Some(path)),
                        name,
                        caption,
                    );
                    self.store_message(
                        Message {
                            id: id.clone(),
                            chat,
                            sender: self.me(),
                            sender_name: None,
                            from_me: true,
                            timestamp: id
                                .parse::<i64>()
                                .map_or_else(|_| crate::util::now(), |ms| ms / 1000),
                            history_order: None,
                            content,
                            status: Delivery::Sent,
                            delivered_at: None,
                            read_at: None,
                            quoted: None,
                            reactions: Vec::new(),
                            edited: false,
                            mentions: Vec::new(),
                            forwarded: false,
                            thumbnail: None,
                        },
                        None,
                        None,
                    );
                }
                Err(error) => self.emit(Event::Error(
                    crate::i18n::gettext(self.locale, "{name} not sent: {error}")
                        .replace("{name}", &name)
                        .replace("{error}", &error),
                )),
            },
        }
    }
}

/// Teams HTML as the plain text the chat view shows: breaks kept as lines,
/// tags dropped, entities decoded.
pub fn html_to_text(html: &str) -> String {
    let mut text = String::with_capacity(html.len());
    let mut rest = html;
    while let Some(start) = rest.find('<') {
        text.push_str(&rest[..start]);
        let Some(end) = rest[start..].find('>') else {
            rest = "";
            break;
        };
        let tag = rest[start + 1..start + end].trim().to_ascii_lowercase();
        if tag.starts_with("br") || tag == "/p" || tag == "/div" {
            text.push('\n');
        }
        rest = &rest[start + end + 1..];
    }
    text.push_str(rest);
    let text = text
        .replace("&nbsp;", " ")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&apos;", "'")
        .replace("&amp;", "&")
        .replace("\r\n", "\n");
    text.trim().to_owned()
}

/// Plain text as the HTML Teams sends, as rusty-teams writes it.
pub fn text_to_html(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#39;")
        .replace('\n', "<br>")
}

/// A chat's id when it is a one-to-one or group chat: channels, team threads
/// and service streams are listed alongside them and are left out.
fn is_chat(conversation: &serde_json::Value) -> bool {
    let id = conversation["id"].as_str().unwrap_or_default();
    if id.ends_with("@unq.gbl.spaces") {
        return true;
    }
    let properties = &conversation["threadProperties"];
    match properties["productThreadType"].as_str() {
        Some(kind) => matches!(kind, "OneToOneChat" | "Chat" | "Meeting"),
        None => match properties["threadType"].as_str() {
            Some("chat") => id.starts_with("19:"),
            Some("meeting") => true,
            _ => false,
        },
    }
}

/// Teams' notes-to-self conversation, which the app files as the chat with ourselves.
const NOTES: &str = "48:notes";

/// The conversation Teams knows a chat by: the chat with ourselves is its notes.
fn conversation_of<'a>(chat: &'a str, me: &str) -> &'a str {
    if chat == me { NOTES } else { chat }
}

/// The chat a Teams conversation is filed under.
fn chat_of(conversation: &str, me: &str) -> String {
    if conversation == NOTES {
        me.to_owned()
    } else {
        // A channel reply's conversation is `<channel>;messageid=<post>`.
        conversation
            .split(";messageid=")
            .next()
            .unwrap_or(conversation)
            .to_owned()
    }
}

/// The archive meta key of the post a channel reply answers.
fn root_key(chat: &str, id: &str) -> String {
    format!("teams_root:{chat}:{id}")
}

/// Teams' name for a reaction, for the ones it has.
fn reaction_key(emoji: &str) -> Option<&'static str> {
    match emoji.trim_end_matches('\u{fe0f}') {
        "👍" => Some("like"),
        "❤" => Some("heart"),
        "😂" => Some("laugh"),
        "😮" => Some("surprised"),
        "😢" => Some("sad"),
        "😡" => Some("angry"),
        _ => None,
    }
}

/// Where a post goes: a channel's id takes a new post at its root, any
/// other conversation a chat message.
fn conversation_ref(conversation: &str) -> teams_chatsvc::ConversationRef {
    if conversation.ends_with("@thread.tacv2") {
        teams_chatsvc::ConversationRef::channel_root(conversation)
    } else {
        teams_chatsvc::ConversationRef::chat(conversation)
    }
}

/// The id of a one-to-one chat not yet written in: Teams names it after its
/// two members in order, and creates it with the first message.
pub(super) fn one_to_one_id(a: &str, b: &str) -> String {
    let (first, second) = if a <= b { (a, b) } else { (b, a) };
    format!("19:{first}_{second}@unq.gbl.spaces")
}

/// The same pair the other way round, which older chats may be filed under.
fn reversed_one_to_one(chat: &str) -> String {
    match chat
        .strip_prefix("19:")
        .and_then(|pair| pair.strip_suffix("@unq.gbl.spaces"))
        .and_then(|pair| pair.split_once('_'))
    {
        Some((a, b)) => format!("19:{b}_{a}@unq.gbl.spaces"),
        None => chat.to_owned(),
    }
}

/// The other person's id in a one-to-one chat, `19:{a}_{b}@unq.gbl.spaces`.
fn other_in_one_to_one(chat: &str, my_guid: &str) -> Option<String> {
    let pair = chat.strip_prefix("19:")?.strip_suffix("@unq.gbl.spaces")?;
    let (a, b) = pair.split_once('_')?;
    Some(if a == my_guid { b } else { a }.to_owned())
}

/// A message as the chat view shows it, or `None` for system events, calls
/// and the like, and for deleted messages.
fn received(message: &serde_json::Value) -> Option<Received> {
    let kind = message["messagetype"].as_str().unwrap_or_default();
    if kind != "Text" && !kind.starts_with("RichText") {
        return None;
    }
    if message["properties"]["deletetime"]
        .as_str()
        .is_some_and(|time| !time.is_empty())
        || message["properties"]["deletetime"].as_i64().is_some()
    {
        return None;
    }
    let id = teams_chatsvc::id_text(&message["id"])?;
    let sender = message["from"].as_str()?.rsplit('/').next()?.to_owned();
    let timestamp = message["originalarrivaltime"]
        .as_str()
        .or_else(|| message["composetime"].as_str())
        .and_then(|time| chrono::DateTime::parse_from_rfc3339(time).ok())
        .map_or_else(crate::util::now, |time| time.timestamp());
    let content = message["content"].as_str().unwrap_or_default();
    let text = if kind == "Text" {
        content.to_owned()
    } else {
        html_to_text(content)
    };
    Some(Received {
        id,
        sender,
        sender_name: message["imdisplayname"]
            .as_str()
            .map(str::to_owned)
            .filter(|name| !name.is_empty()),
        timestamp,
        text,
        file: attachment(message),
        edited: message["properties"]["edittime"]
            .as_str()
            .is_some_and(|time| !time.is_empty())
            || message["properties"]["edittime"].as_i64().is_some(),
        root: message["conversationLink"]
            .as_str()
            .or_else(|| message["conversationid"].as_str())
            .and_then(|link| link.split(";messageid=").nth(1))
            .map(str::to_owned)
            .filter(|root| *root != id_of(message)),
    })
}

/// A message's own id, as text.
fn id_of(message: &serde_json::Value) -> String {
    teams_chatsvc::id_text(&message["id"]).unwrap_or_default()
}

/// The first file a message carries: one of its OneDrive/SharePoint files,
/// else a picture Teams keeps in the message itself.
fn attachment(message: &serde_json::Value) -> Option<TeamsFile> {
    // `files` is JSON written as text, or sometimes the array itself.
    let files = &message["properties"]["files"];
    let files = match files.as_str() {
        Some(text) => serde_json::from_str(text).unwrap_or_default(),
        None => files.clone(),
    };
    if let Some(file) = files.as_array().and_then(|files| files.first()) {
        let url = file["fileInfo"]["fileUrl"]
            .as_str()
            .or_else(|| file["objectUrl"].as_str())?;
        let name = file["fileName"]
            .as_str()
            .or_else(|| file["title"].as_str())
            .unwrap_or("file");
        return Some(TeamsFile {
            name: name.to_owned(),
            url: url.to_owned(),
            image: false,
        });
    }
    let content = message["content"].as_str()?;
    let start = content.find("<img")?;
    let tag = &content[start..start + content[start..].find('>')?];
    // Emoji are pictures too; only an uploaded image is an attachment.
    if !tag.contains("AMSImage") {
        return None;
    }
    let src = tag.split("src=\"").nth(1)?.split('"').next()?;
    Some(TeamsFile {
        name: "image.png".to_owned(),
        url: src.replace("&amp;", "&"),
        image: true,
    })
}

/// The SharePoint site a file address lives in, as Teams' `baseUrl` names it:
/// the address up to the segment after `/personal/` or `/sites/`.
fn site_url(url: &str) -> String {
    for marker in ["/personal/", "/sites/"] {
        if let Some(start) = url.find(marker) {
            let after = start + marker.len();
            let end = url[after..]
                .find('/')
                .map_or(url.len(), |slash| after + slash + 1);
            return url[..end].to_owned();
        }
    }
    String::new()
}

/// A message's properties as the Teams web app sends them, with `files` as
/// the JSON text of its file entries.
fn properties(files: &serde_json::Value) -> serde_json::Value {
    serde_json::json!({
        "importance": "", "links": "[]", "mentions": "[]", "onbehalfof": null,
        "files": files.to_string(), "qtdMsgs": "[]", "formatVariant": "TEAMS",
    })
}

/// A file's entry in a message's `files`, as the Teams web app writes it.
fn file_entry(name: &str, attachment_id: &str, url: &str) -> serde_json::Value {
    let extension = name
        .rsplit_once('.')
        .map(|(_, extension)| extension.to_ascii_lowercase())
        .unwrap_or_default();
    let site = site_url(url);
    serde_json::json!({
        "@type": "http://schema.skype.com/File", "version": 2,
        "id": attachment_id, "itemid": attachment_id, "baseUrl": site,
        "type": extension, "fileType": extension, "title": name, "fileName": name,
        "state": "active", "objectUrl": url,
        "fileInfo": {"itemId": null, "fileUrl": url, "siteUrl": site,
                     "serverRelativeUrl": "", "shareUrl": null, "shareId": null},
        "fileChicletState": {"serviceName": "p2p", "state": "active"},
        "permissionScope": "users",
    })
}

#[cfg(not(windows))]
async fn session(
    generation: u64,
    _folder: PathBuf,
    commands: mpsc::UnboundedSender<Command>,
    _requests: mpsc::UnboundedReceiver<Out>,
) {
    let _ = commands.send(Command::TeamsIncoming {
        generation,
        incoming: Box::new(Incoming::Failed(
            "Microsoft Teams accounts sign in through WebView2, which needs Windows.".to_owned(),
        )),
    });
}

#[cfg(windows)]
fn log_line(line: &str) {
    log::debug!("teams webview: {line}");
}

/// Signs in, lists the chats and listens until the worker ends it.
#[cfg(windows)]
async fn session(
    generation: u64,
    folder: PathBuf,
    commands: mpsc::UnboundedSender<Command>,
    mut requests: mpsc::UnboundedReceiver<Out>,
) {
    use teams_chatsvc::{ChatListing, Messages, Realtime, RealtimeEvent};
    let report = |incoming: Incoming| {
        let _ = commands.send(Command::TeamsIncoming {
            generation,
            incoming: Box::new(incoming),
        });
    };
    teams_session::ensure_crypto_provider();
    // shortcut: the WebView2 host has no way to stop; it lives until Parley Hub quits.
    let transport = teams_webview::start(teams_webview::HostConfig {
        user_data_folder: folder,
        window_title: "Parley Hub: Microsoft Teams".into(),
        log: log_line,
    });
    let session = match teams_session::Session::with_transport(
        transport.clone(),
        teams_session::SessionConfig::for_app(),
    )
    .await
    {
        Ok(session) => session,
        Err(error) => {
            report(Incoming::Failed(format!("Could not open Teams: {error}")));
            return;
        }
    };
    // Until the person signs in, each call waits for the sign-in window.
    let graph = teams_graph::Graph::new(session.clone());
    let me = loop {
        match graph.me().await {
            Ok(me) => break me,
            Err(teams_graph::Error::Session(
                teams_session::Error::LoginRequired(_) | teams_session::Error::NoFreshToken { .. },
            )) => {}
            Err(error) => {
                report(Incoming::Failed(format!(
                    "Could not sign in to Teams: {error}"
                )));
                return;
            }
        }
    };
    let my_guid = me.id.clone();
    let my_id = format!("8:orgid:{my_guid}");
    // The call engine runs beside the session, on the same web view.
    let (calls, call_requests) = mpsc::unbounded_channel();
    {
        let commands = commands.clone();
        tokio::spawn(super::teams_calls::run(
            transport.clone(),
            my_guid.clone(),
            move |news| {
                let _ = commands.send(Command::TeamsIncoming {
                    generation,
                    incoming: Box::new(Incoming::Call(news)),
                });
            },
            call_requests,
        ));
    }
    report(Incoming::Online {
        id: my_id.clone(),
        name: me.display_name.clone().unwrap_or_else(|| my_id.clone()),
    });
    // Keeps the sign-in across restarts; WebView2 drops MSAL's cookie otherwise.
    let keeper = session.clone();
    tokio::spawn(async move {
        for attempt in 0..10u32 {
            if matches!(keeper.persist_msal_key().await, Ok(true)) {
                break;
            }
            tokio::time::sleep(Duration::from_secs(5 << attempt.min(5))).await;
        }
    });
    let listing = ChatListing::new(&session);
    panels(&session, &graph, &report).await;
    let chats = list_chats(&session, &listing, &my_guid).await;
    let recent: Vec<ChatId> = chats.iter().take(20).map(|chat| chat.id.clone()).collect();
    report(Incoming::Chats(chats));
    for chat in recent {
        history(&listing, &chat, &chat, &report).await;
    }
    let mut realtime = Realtime::start(&session).await.ok();
    let searches = Arc::new(std::sync::atomic::AtomicU64::new(0));
    loop {
        tokio::select! {
            event = async {
                match realtime.as_mut() {
                    Some(realtime) => realtime.recv().await,
                    None => std::future::pending().await,
                }
            } => match event {
                Some(RealtimeEvent::Message(event)) => {
                    let Some(conversation) = event.conversation_id.clone() else { continue };
                    let chat = chat_of(&conversation, &my_id);
                    let message = match &event.message_id {
                        Some(id) => listing.message(&conversation, id).await.ok().into_iter().collect(),
                        None => listing
                            .messages(&conversation, None, 5)
                            .await
                            .map(|page| page.messages)
                            .unwrap_or_default(),
                    };
                    let messages: Vec<Received> = message.iter().filter_map(received).collect();
                    if !messages.is_empty() {
                        report(Incoming::Messages { chat, messages, history: false });
                    }
                }
                Some(_) => {}
                // The connection dropped: start listening again.
                None => realtime = Realtime::start(&session).await.ok(),
            },
            request = requests.recv() => match request {
                Some(Out::History { chat }) => {
                    history(&listing, &chat, conversation_of(&chat, &my_id), &report).await
                }
                Some(Out::Call(request)) => {
                    let request = with_members(request, &listing, &my_guid).await;
                    let _ = calls.send(request);
                }
                Some(Out::Send { chat, text, root }) => {
                    let properties = properties(&serde_json::json!([]));
                    let conversation = conversation_of(&chat, &my_id);
                    let target = match &root {
                        Some(root) => teams_chatsvc::ConversationRef::channel_reply(conversation, root),
                        None => conversation_ref(conversation),
                    };
                    let result = Messages::new(&session)
                        .post_message(
                            &target,
                            &text_to_html(&text),
                            me.display_name.as_deref().unwrap_or_default(),
                            &properties,
                        )
                        .await
                        .map_err(|error| error.to_string());
                    report(Incoming::Sent { chat, text, result });
                }
                Some(Out::Photo { id, person, path }) => {
                    let guid = person.strip_prefix("8:orgid:").unwrap_or(&person).to_owned();
                    let photo = graph
                        .user_photos(&[guid])
                        .await
                        .ok()
                        .and_then(|mut photos| photos.pop())
                        .and_then(Result::ok)
                        .flatten();
                    let path = photo.and_then(|photo| {
                        std::fs::create_dir_all(path.parent()?).ok()?;
                        std::fs::write(&path, &photo.bytes).ok()?;
                        Some(path)
                    });
                    report(Incoming::Avatar { id, path });
                }
                Some(Out::SendFiles { chat, paths, caption }) => {
                    let conversation = conversation_of(&chat, &my_id).to_owned();
                    let name = me.display_name.clone().unwrap_or_default();
                    let mut caption = caption.filter(|caption| !caption.trim().is_empty());
                    for path in paths {
                        let file_name = path
                            .file_name()
                            .map(|name| name.to_string_lossy().into_owned())
                            .unwrap_or_else(|| "file".to_owned());
                        let sending = caption.take();
                        let result = send_file(
                            &session, &graph, &listing, &conversation, &my_guid, &name, &path,
                            &file_name, sending.as_deref(),
                        )
                        .await
                        .map(|id| (id, sending));
                        report(Incoming::SentFile { chat: chat.clone(), path, name: file_name, result });
                    }
                }
                Some(Out::Download { chat, id, card, file, path }) => {
                    let result = download(&session, &graph, &file, path).await;
                    let _ = commands.send(Command::Downloaded { card, chat, id, result });
                }
                Some(Out::Panels) => panels(&session, &graph, &report).await,
                Some(Out::React { chat, id, key }) => {
                    let target = conversation_ref(conversation_of(&chat, &my_id));
                    if let Err(error) = Messages::new(&session).set_emotion(&target, &id, &key).await {
                        log::warn!("teams: reaction not sent: {error}");
                    }
                }
                Some(Out::Edit { chat, id, text }) => {
                    let conversation = conversation_of(&chat, &my_id).to_owned();
                    let target = conversation_ref(&conversation);
                    match Messages::new(&session).edit_message(&target, &id, &text_to_html(&text)).await {
                        // Read back, so the chat shows the text as Teams keeps it.
                        Ok(()) => {
                            if let Ok(message) = listing.message(&conversation, &id).await
                                && let Some(received) = received(&message)
                            {
                                report(Incoming::Messages { chat, messages: vec![received], history: true });
                            }
                        }
                        Err(error) => log::warn!("teams: message not edited: {error}"),
                    }
                }
                Some(Out::Delete { chat, id }) => {
                    let target = conversation_ref(conversation_of(&chat, &my_id));
                    match Messages::new(&session).soft_delete_message(&target, &id).await {
                        Ok(()) => report(Incoming::Deleted { chat, id }),
                        Err(error) => log::warn!("teams: message not deleted: {error}"),
                    }
                }
                Some(Out::Typing { chat, active }) => {
                    let target = conversation_ref(conversation_of(&chat, &my_id));
                    let _ = Messages::new(&session).send_typing(&target, active).await;
                }
                Some(Out::SearchPeople { query }) => {
                    // Off the session's loop: typing must not hold messages up.
                    // Only the last query typed in a short pause is looked up.
                    let asked = searches.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
                    let latest = searches.clone();
                    let graph = teams_graph::Graph::new(session.clone());
                    let lookup = teams_chatsvc::UserProfiles::new(&session);
                    let chats = teams_chatsvc::ChatListing::new(&session);
                    let my_guid = my_guid.clone();
                    let commands = commands.clone();
                    tokio::spawn(async move {
                        tokio::time::sleep(Duration::from_millis(400)).await;
                        if latest.load(std::sync::atomic::Ordering::SeqCst) != asked {
                            return;
                        }
                        let mut people: Vec<(String, String, Option<String>)> = graph
                            .search_people(&query)
                            .await
                            .unwrap_or_default()
                            .into_iter()
                            .map(|user| {
                                let mail = user.mail.clone().or(user.user_principal_name.clone());
                                let name = user
                                    .display_name
                                    .or(user.mail)
                                    .unwrap_or_else(|| user.id.clone());
                                (user.id, name, mail)
                            })
                            .collect();
                        // Teams finds someone of another organization only by
                        // their full address, as its own search box does.
                        if query.contains('@') {
                            for profile in lookup.search_external(&query).await.unwrap_or_default() {
                                let guid = profile.user_id.rsplit(':').next().unwrap_or_default().to_owned();
                                if guid.is_empty() || people.iter().any(|(id, _, _)| *id == guid) {
                                    continue;
                                }
                                let mail = profile.email.clone().or_else(|| Some(query.clone()));
                                let name = profile
                                    .display_name
                                    .or(profile.email)
                                    .unwrap_or_else(|| query.clone());
                                people.push((guid, name, mail));
                            }
                        }
                        people.retain(|(guid, _, _)| *guid != my_guid);
                        if people.is_empty() {
                            return;
                        }
                        // Each person's one-to-one chat: the one Teams already
                        // has, in whichever order it wrote the pair, or a new one.
                        let mut found = Vec::with_capacity(people.len());
                        for (guid, name, mail) in people.into_iter().take(8) {
                            let sorted = one_to_one_id(&my_guid, &guid);
                            let reversed = reversed_one_to_one(&sorted);
                            let chat = if chats.conversation(&sorted).await.is_err()
                                && chats.conversation(&reversed).await.is_ok()
                            {
                                reversed
                            } else {
                                sorted
                            };
                            found.push((chat, name, mail));
                        }
                        let people = found;
                        let _ = commands.send(Command::TeamsIncoming {
                            generation,
                            incoming: Box::new(Incoming::People(people)),
                        });
                    });
                }
                Some(Out::Read { chat, through_ms }) => {
                    let horizon = teams_chatsvc::read_horizon::read_up_to(
                        chrono::DateTime::from_timestamp_millis(through_ms).unwrap_or_default(),
                        chrono::Utc::now(),
                    );
                    let _ = teams_chatsvc::Conversations::new(&session)
                        .set_read_horizon(conversation_of(&chat, &my_id), &horizon)
                        .await;
                }
                Some(Out::End) | None => break,
            },
        }
    }
    if let Some(realtime) = realtime {
        realtime.stop().await;
    }
}

/// Sends one file: a picture inline through Teams' image store, anything
/// else through OneDrive, shared with the chat's members. Returns the
/// message's id on Teams.
#[cfg(windows)]
#[expect(clippy::too_many_arguments)]
async fn send_file(
    session: &teams_session::Session,
    graph: &teams_graph::Graph,
    listing: &teams_chatsvc::ChatListing,
    conversation: &str,
    my_guid: &str,
    display_name: &str,
    path: &std::path::Path,
    file_name: &str,
    caption: Option<&str>,
) -> Result<String, String> {
    use teams_chatsvc::Messages;
    // shortcut: the file is read whole, as rusty-teams' upload takes it; stream it if large files matter.
    let bytes = tokio::fs::read(path)
        .await
        .map_err(|error| format!("{}: {error}", path.display()))?;
    let caption = caption.map(text_to_html).unwrap_or_default();
    let mime = mime_guess2::from_path(path).first_or_octet_stream();
    let (html, files) = if mime.type_() == "image" {
        let extension = mime.subtype().as_str().to_owned();
        let image = teams_chatsvc::ams::Ams::new(session)
            .upload_image(conversation, &bytes, &format!("image.{extension}"))
            .await
            .map_err(|error| error.to_string())?;
        let tag = format!(
            r#"<img itemtype="http://schema.skype.com/AMSImage" itemscope="" src="{}" itemid="{}" alt="image">"#,
            image.url, image.object_id
        );
        (format!("{caption}<p>{tag}</p>"), serde_json::json!([]))
    } else {
        let uploaded = graph
            .upload_file(
                &teams_graph::UploadDestination::ChatFiles,
                file_name,
                &bytes,
                &|_| {},
            )
            .await
            .map_err(|error| error.to_string())?;
        let mut reference = uploaded
            .reference()
            .ok_or_else(|| "OneDrive did not describe the uploaded file".to_owned())?;
        // An upload grants no one access: the chat's members are invited to it.
        let recipients: Vec<teams_graph::Recipient> = members(listing, conversation, my_guid)
            .await
            .into_iter()
            .map(teams_graph::Recipient::ObjectId)
            .collect();
        if let Some(link) = graph
            .share_item(&uploaded, &recipients)
            .await
            .map_err(|error| format!("could not share it with the chat: {error}"))?
        {
            reference.content_url = link;
        }
        (
            caption,
            serde_json::json!([file_entry(
                &reference.name,
                &reference.attachment_id,
                &reference.content_url
            )]),
        )
    };
    Messages::new(session)
        .post_message(
            &conversation_ref(conversation),
            &html,
            display_name,
            &properties(&files),
        )
        .await
        .map_err(|error| error.to_string())
}

/// A group call with its callees filled in: every member of the chat but us.
#[cfg(windows)]
async fn with_members(
    request: super::teams_calls::CallOut,
    listing: &teams_chatsvc::ChatListing,
    my_guid: &str,
) -> super::teams_calls::CallOut {
    use super::teams_calls::CallOut;
    match request {
        CallOut::Place {
            chat,
            callees,
            video,
            group: true,
            generation,
        } if callees.is_empty() => {
            let callees = match listing.thread(&chat).await {
                Ok(thread) => group_callees(&thread, my_guid),
                Err(error) => {
                    log::warn!("teams calls: could not list the group's members: {error}");
                    Vec::new()
                }
            };
            CallOut::Place {
                chat,
                callees,
                video,
                group: true,
                generation,
            }
        }
        other => other,
    }
}

/// The people a group call rings, by id and name: everyone in the thread but
/// us and anyone not a person (bots and the like).
#[cfg(any(windows, test))]
fn group_callees(thread: &serde_json::Value, my_guid: &str) -> Vec<(String, String)> {
    thread["members"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|member| {
            let id = member["id"].as_str()?;
            let guid = id.strip_prefix("8:orgid:")?;
            (guid != my_guid).then(|| {
                let name = member["friendlyName"]
                    .as_str()
                    .or_else(|| member["displayName"].as_str())
                    .unwrap_or_default();
                (id.to_owned(), name.to_owned())
            })
        })
        .collect()
}

/// Whether a chat can be called as a group: a group chat, not a channel or
/// a meeting's chat, which Teams calls as meetings.
fn group_callable(chat: &str) -> bool {
    chat.starts_with("19:") && chat.ends_with("@thread.v2") && !meeting_chat(chat)
}

/// Whether a chat is a meeting's chat, whose call is its meeting.
fn meeting_chat(chat: &str) -> bool {
    chat.starts_with("19:meeting_") && chat.ends_with("@thread.v2")
}

/// The people a file is shared with: everyone in the chat but us.
#[cfg(windows)]
async fn members(
    listing: &teams_chatsvc::ChatListing,
    conversation: &str,
    my_guid: &str,
) -> Vec<String> {
    if conversation == NOTES {
        return Vec::new();
    }
    if let Some(other) = other_in_one_to_one(conversation, my_guid) {
        return vec![other];
    }
    let Ok(thread) = listing.thread(conversation).await else {
        return Vec::new();
    };
    thread["members"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|member| member["id"].as_str()?.strip_prefix("8:orgid:"))
        .filter(|guid| *guid != my_guid)
        .map(str::to_owned)
        .collect()
}

/// Fetches a file a message carries to `path`.
#[cfg(windows)]
async fn download(
    session: &teams_session::Session,
    graph: &teams_graph::Graph,
    file: &TeamsFile,
    path: PathBuf,
) -> Result<PathBuf, String> {
    use std::io::Write;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|error| error.to_string())?;
    }
    if file.image {
        let bytes = if teams_chatsvc::is_ams_image_url(&file.url) {
            teams_chatsvc::ams::Ams::new(session)
                .download_image(&file.url)
                .await
                .map(|image| image.bytes)
                .map_err(|error| error.to_string())?
        } else if teams_chatsvc::is_link_image_url(&file.url) {
            teams_chatsvc::Messages::new(session)
                .link_image(&file.url)
                .await
                .map(|image| image.bytes)
                .map_err(|error| error.to_string())?
        } else {
            graph
                .download_hosted_content(&file.url)
                .await
                .map(|image| image.bytes)
                .map_err(|error| error.to_string())?
        };
        std::fs::write(&path, bytes).map_err(|error| error.to_string())?;
        return Ok(path);
    }
    let shared = graph
        .resolve_share(&file.url)
        .await
        .map_err(|error| error.to_string())?;
    let mut out = std::fs::File::create(&path).map_err(|error| error.to_string())?;
    for (start, end) in teams_graph::download_ranges(shared.size, teams_graph::DOWNLOAD_CHUNK_BYTES)
    {
        let last = end + 1 == shared.size;
        let chunk = graph
            .download_range(&shared.download_url, start, (!last).then_some(end))
            .await
            .map_err(|error| error.to_string())?;
        out.write_all(&chunk).map_err(|error| error.to_string())?;
    }
    Ok(path)
}

/// Reads the teams with their channels and the activity feed, for the rail's
/// Teams tabs.
#[cfg(windows)]
async fn panels(
    session: &teams_session::Session,
    graph: &teams_graph::Graph,
    report: &(dyn Fn(Incoming) + Sync),
) {
    if let Ok(teams) = graph.joined_teams().await {
        let mut listed = Vec::with_capacity(teams.len());
        for team in teams {
            let channels = graph
                .channels(&team.id)
                .await
                .unwrap_or_default()
                .into_iter()
                .map(|channel| (channel.id, channel.display_name))
                .collect();
            listed.push((team.display_name, channels));
        }
        listed.sort_by(|a, b| a.0.to_lowercase().cmp(&b.0.to_lowercase()));
        report(Incoming::Channels(listed));
    }
    if let Ok(snapshot) = teams_chatsvc::ActivityFeed::new(session).snapshot().await {
        let mut items: Vec<crate::model::TeamsActivity> = snapshot
            .items
            .iter()
            .map(|item| crate::model::TeamsActivity {
                chat: item.source_thread_id.clone(),
                place: item.thread_topic.clone().unwrap_or_default(),
                who: item.source_user_name.clone(),
                preview: html_to_text(&item.preview),
                timestamp: item.timestamp_ms / 1000,
                read: snapshot.is_read(item),
            })
            .collect();
        items.sort_by(|a, b| b.timestamp.cmp(&a.timestamp));
        report(Incoming::Activity(items));
    }
}

/// The newest chats, named by their topic or by the people in them.
#[cfg(windows)]
async fn list_chats(
    session: &teams_session::Session,
    listing: &teams_chatsvc::ChatListing,
    my_guid: &str,
) -> Vec<ChatEntry> {
    let mut conversations = Vec::new();
    let mut url = listing.first_page_url(100);
    // The newest 200 chats: channels and service streams share the list and do
    // not count. Older chats are found by searching for the person.
    for _ in 0..10 {
        let Ok(page) = listing.page(&url).await else {
            break;
        };
        conversations.extend(page.conversations.into_iter().filter(is_chat));
        match page.next_url {
            Some(next) if conversations.len() < 200 => url = next,
            _ => break,
        }
    }
    let others: Vec<String> = conversations
        .iter()
        .filter_map(|conversation| other_in_one_to_one(conversation["id"].as_str()?, my_guid))
        .collect();
    let lookup = teams_chatsvc::UserProfiles::new(session);
    let mut profiles = lookup.fetch(&others).await.unwrap_or_default();
    // The directory answers only for our own organization; people of others
    // are looked up as federated, as rusty-teams' own client does.
    let missing: Vec<String> = others
        .iter()
        .filter(|guid| {
            !profiles
                .iter()
                .any(|profile| profile.user_id.ends_with(guid.as_str()))
        })
        .cloned()
        .collect();
    if !missing.is_empty()
        && let Ok(federated) = lookup.fetch_federated(&missing).await
    {
        profiles.extend(federated);
    }
    let names: std::collections::HashMap<String, String> = profiles
        .into_iter()
        .filter_map(|profile| {
            let guid = profile.user_id.rsplit(':').next()?.to_owned();
            Some((guid, profile.display_name?))
        })
        .collect();
    let mut chats = Vec::with_capacity(conversations.len());
    for conversation in conversations {
        let Some(id) = conversation["id"].as_str().map(str::to_owned) else {
            continue;
        };
        let topic = conversation["threadProperties"]["topic"]
            .as_str()
            .map(str::trim)
            .filter(|topic| !topic.is_empty())
            .map(str::to_owned);
        let name = match topic {
            Some(topic) => topic,
            None => match other_in_one_to_one(&id, my_guid) {
                Some(other) => names.get(&other).cloned().unwrap_or(other),
                None => teams_chatsvc::aggregator_chat(session, &id)
                    .await
                    .ok()
                    .and_then(|chat| chat["title"].as_str().map(str::to_owned))
                    .filter(|title| !title.trim().is_empty())
                    .unwrap_or_else(|| "Teams chat".to_owned()),
            },
        };
        let horizon = teams_chatsvc::ReadHorizon::from_conversation(&conversation);
        let unread = horizon.is_unread(&format!("8:orgid:{my_guid}"));
        chats.push(ChatEntry {
            id,
            name,
            unread,
            last_activity: horizon.last_message_ms / 1000,
        });
    }
    chats
}

/// Reports a chat's newest messages as history.
#[cfg(windows)]
async fn history(
    listing: &teams_chatsvc::ChatListing,
    chat: &str,
    conversation: &str,
    report: &(dyn Fn(Incoming) + Sync),
) {
    if let Ok(page) = listing.messages(conversation, None, 30).await {
        let messages: Vec<Received> = page.messages.iter().filter_map(received).collect();
        if !messages.is_empty() {
            report(Incoming::Messages {
                chat: chat.to_owned(),
                messages,
                history: true,
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn teams_html_reads_as_text_and_text_goes_out_as_html() {
        assert_eq!(
            html_to_text("<p>Oi &amp; tudo bem?</p><p>linha&nbsp;2<br/>linha 3</p>"),
            "Oi & tudo bem?\nlinha 2\nlinha 3"
        );
        assert_eq!(text_to_html("a < b\n\"c\""), "a &lt; b<br>&quot;c&quot;");
        assert_eq!(html_to_text(&text_to_html("x & y\nz")), "x & y\nz");
    }

    #[test]
    fn a_group_call_rings_every_person_in_the_chat_but_us() {
        let thread = serde_json::json!({"members": [
            {"id": "8:orgid:me", "friendlyName": "Me"},
            {"id": "8:orgid:ana", "friendlyName": "Ana"},
            {"id": "28:bot"},
            {"id": "8:orgid:bia"},
        ]});
        assert_eq!(
            group_callees(&thread, "me"),
            [
                ("8:orgid:ana".to_owned(), "Ana".to_owned()),
                ("8:orgid:bia".to_owned(), String::new())
            ]
        );
        assert!(group_callable("19:x@thread.v2"));
        assert!(!group_callable("19:meeting_x@thread.v2"));
        assert!(meeting_chat("19:meeting_x@thread.v2"));
        assert!(!meeting_chat("19:x@thread.v2"));
        assert!(!meeting_chat("19:a_b@unq.gbl.spaces"));
        assert!(!group_callable("19:x@thread.tacv2"));
    }

    #[test]
    fn chats_are_kept_and_channels_left_out() {
        let chat = |id: &str, kind: Option<&str>| serde_json::json!({"id": id, "threadProperties": {"productThreadType": kind}});
        assert!(is_chat(&chat("19:a_b@unq.gbl.spaces", None)));
        assert!(is_chat(&chat("19:x@thread.v2", Some("Chat"))));
        assert!(!is_chat(&chat(
            "19:x@thread.tacv2",
            Some("TeamsStandardChannel")
        )));
        assert!(!is_chat(&chat("48:notes", None)));
        assert_eq!(
            other_in_one_to_one("19:me_ana@unq.gbl.spaces", "me").as_deref(),
            Some("ana")
        );
        // A chat not yet written in is named after its two members in order.
        assert_eq!(one_to_one_id("b", "a"), "19:a_b@unq.gbl.spaces");
        assert_eq!(
            reversed_one_to_one("19:a_b@unq.gbl.spaces"),
            "19:b_a@unq.gbl.spaces"
        );
        // A channel is a group, and a post there starts at its root.
        assert_eq!(ChatKind::from_id("19:c@thread.tacv2"), ChatKind::Group);
        assert!(matches!(
            conversation_ref("19:c@thread.tacv2"),
            teams_chatsvc::ConversationRef::ChannelRoot { .. }
        ));
        assert!(matches!(
            conversation_ref("19:a_b@unq.gbl.spaces"),
            teams_chatsvc::ConversationRef::Chat { .. }
        ));
        // Group chats and meetings are groups; one-to-one chats are not.
        use crate::model::ChatKind;
        assert_eq!(ChatKind::from_id("19:x@thread.v2"), ChatKind::Group);
        assert_eq!(ChatKind::from_id("19:meeting_x@thread.v2"), ChatKind::Group);
        assert_eq!(ChatKind::from_id("19:a_b@unq.gbl.spaces"), ChatKind::Direct);
        assert_eq!(
            other_in_one_to_one(&one_to_one_id("me", "ana"), "me").as_deref(),
            Some("ana")
        );
        // The chat with ourselves is Teams' notes, both ways.
        assert_eq!(conversation_of("8:orgid:me", "8:orgid:me"), "48:notes");
        assert_eq!(
            conversation_of("19:x@thread.v2", "8:orgid:me"),
            "19:x@thread.v2"
        );
        assert_eq!(chat_of("48:notes", "8:orgid:me"), "8:orgid:me");
        assert_eq!(
            chat_of("19:c@thread.tacv2;messageid=42", "8:orgid:me"),
            "19:c@thread.tacv2"
        );
        assert_eq!(reaction_key("❤\u{fe0f}"), Some("heart"));
        assert_eq!(reaction_key("🦀"), None);
    }

    #[test]
    fn a_message_keeps_its_sender_and_text_and_events_are_skipped() {
        let message = serde_json::json!({
            "id": "1700000000000",
            "messagetype": "RichText/Html",
            "from": "https://emea.ng.msg.teams.microsoft.com/v1/users/ME/contacts/8:orgid:ana",
            "imdisplayname": "Ana",
            "originalarrivaltime": "2023-11-14T22:13:20.000Z",
            "content": "<p>Bom dia</p>",
        });
        assert_eq!(
            received(&message),
            Some(Received {
                id: "1700000000000".into(),
                sender: "8:orgid:ana".into(),
                sender_name: Some("Ana".into()),
                timestamp: 1_700_000_000,
                text: "Bom dia".into(),
                file: None,
                edited: false,
                root: None,
            })
        );
        let with_file = serde_json::json!({
            "id": "2", "messagetype": "RichText/Html",
            "from": "https://x/v1/users/ME/contacts/8:orgid:ana", "content": "<p>segue</p>",
            "properties": {"files": "[{\"fileName\":\"nota.pdf\",\"objectUrl\":\"https://t.sharepoint.com/personal/ana_t/Documents/nota.pdf\"}]"},
        });
        let file = received(&with_file).and_then(|message| message.file);
        assert_eq!(
            file,
            Some(TeamsFile {
                name: "nota.pdf".into(),
                url: "https://t.sharepoint.com/personal/ana_t/Documents/nota.pdf".into(),
                image: false,
            })
        );
        let picture = serde_json::json!({
            "id": "3", "messagetype": "RichText/Html", "from": "https://x/contacts/8:orgid:ana",
            "content": "<p><img itemtype=\"http://schema.skype.com/AMSImage\" src=\"https://eu-api.asm.skype.com/v1/objects/0-x/views/imgo\"></p>",
        });
        assert!(
            received(&picture)
                .and_then(|message| message.file)
                .is_some_and(|file| file.image)
        );
        assert_eq!(
            site_url("https://t-my.sharepoint.com/personal/ann_t_com/Documents/a.pdf"),
            "https://t-my.sharepoint.com/personal/ann_t_com/"
        );
        let event = serde_json::json!({"id": "1", "messagetype": "ThreadActivity/AddMember"});
        assert_eq!(received(&event), None);
    }
}
