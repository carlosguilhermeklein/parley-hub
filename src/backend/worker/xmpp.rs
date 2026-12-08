//! Openfire/Spark accounts over XMPP.
//!
//! The worker keeps its archive, its chat list and every command that needs
//! no network; this module stands in for WhatsApp's connection. A session
//! runs on its own task: a STARTTLS connection that trusts only the pinned
//! server certificate, the roster as contacts, presence, and one-to-one text.
//! What it hears comes back to the worker as `Command::XmppIncoming`.

use std::borrow::Cow;
use std::io::{self, Read};
use std::sync::{Arc, Mutex as StdMutex};

use futures::StreamExt;
use sasl::common::{ChannelBinding, Credentials};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncReadExt, AsyncWriteExt, BufStream};
use tokio::net::TcpStream;
use tokio_xmpp::connect::ServerConnector;
use tokio_xmpp::error::{Error as XmppError, ProtocolError};
use tokio_xmpp::jid::{BareJid, Jid};
use tokio_xmpp::minidom::Element;
use tokio_xmpp::parsers::chatstates::ChatState;
use tokio_xmpp::parsers::delay::Delay;
use tokio_xmpp::parsers::disco::{
    DiscoInfoQuery, DiscoInfoResult, DiscoItemsQuery, DiscoItemsResult,
};
use tokio_xmpp::parsers::http_upload::{SlotRequest, SlotResult};
use tokio_xmpp::parsers::iq::Iq;
use tokio_xmpp::parsers::message::{Id, Lang, Message as XmppMessage, MessageType};
use tokio_xmpp::parsers::muc::Muc;
use tokio_xmpp::parsers::muc::muc::History;
use tokio_xmpp::parsers::ns;
use tokio_xmpp::parsers::oob::Oob;
use tokio_xmpp::parsers::presence::{Presence, Type as PresenceType};
use tokio_xmpp::parsers::receipts::{Received as Receipt, Request as ReceiptRequest};
use tokio_xmpp::parsers::roster::Roster;
use tokio_xmpp::parsers::stanza_error::{DefinedCondition, ErrorType, StanzaError};
use tokio_xmpp::rustls;
use tokio_xmpp::xmlstream::{
    FallibleStreamElement, PendingFeaturesRecv, StreamHeader, Timeouts, initiate_stream,
};
use tokio_xmpp::{Client, Event as XmppEvent, IqRequest, IqResponse, Stanza};

use super::*;
use crate::settings::XmppAccount;

/// The archive meta key of the roster's groups, as `[(jid, [group])]` JSON.
const GROUPS_META: &str = "xmpp_groups";
const NS_ATTENTION: &str = "urn:xmpp:attention:0";
const NS_SPARK_BUZZ: &str = "http://www.jivesoftware.com/spark";
const NS_REPLY: &str = "urn:xmpp:reply:0";
const NS_FALLBACK: &str = "urn:xmpp:fallback:0";
/// How long signing in may take before it counts as unreachable.
const SIGN_IN_PATIENCE: Duration = Duration::from_secs(20);
/// How long a message may wait for the connection before it counts as failed.
const SEND_PATIENCE: Duration = Duration::from_secs(15);
/// Wait before signing in again after the server could not be reached.
const RETRY_AFTER: Duration = Duration::from_secs(30);

/// The Openfire/Spark side of a worker.
#[derive(Debug, Default)]
pub(super) struct State {
    account: XmppAccount,
    /// Names the running session; reports from an older one are ignored.
    generation: u64,
    out: Option<mpsc::UnboundedSender<Out>>,
    /// A password typed into the sign-in form, saved once it has signed in.
    unsaved_password: Option<String>,
    /// The server's HTTP File Upload service, once found.
    upload: Option<String>,
}

impl State {
    pub(super) fn new(account: XmppAccount) -> Self {
        Self {
            account,
            ..Self::default()
        }
    }
}

/// What the worker asks of a session.
enum Out {
    Send {
        stanza: Stanza,
        chat: ChatId,
        id: String,
    },
    /// A stanza that settles no message, such as a typing state.
    Raw(Stanza),
    /// Enters a room, once per connection.
    Join {
        room: String,
    },
    /// An IQ request; its answer's payload, or why there is none, goes to `reply`.
    Iq {
        to: Jid,
        request: IqRequest,
        reply: tokio::sync::oneshot::Sender<Result<Option<Element>, String>>,
    },
    End,
}

/// What a session reports to the worker.
#[derive(Debug)]
pub enum Incoming {
    /// Signed in as this bare JID.
    Online {
        jid: String,
    },
    /// The session ended before signing in.
    Failed(Failure),
    /// The roster: each contact with the groups it is filed in.
    Roster(Vec<(Contact, Vec<String>)>),
    Message {
        chat: ChatId,
        id: String,
        body: String,
        timestamp: i64,
        /// A file's address, sent the XEP-0066 way.
        file: Option<String>,
        /// In a room: the member's full address and nickname, and whether it is us.
        member: Option<(String, String, bool)>,
        /// A message this one replies to (XEP-0461).
        reply: Option<ReplyMeta>,
    },
    /// The other side called our attention (XEP-0224 / Spark buzz).
    Attention {
        chat: ChatId,
    },
    Presence {
        id: String,
        online: bool,
    },
    /// The other side got our message (XEP-0184).
    Delivered {
        chat: ChatId,
        id: String,
    },
    /// The other side started or stopped typing (XEP-0085).
    Typing {
        chat: ChatId,
        active: bool,
    },
    /// The rooms this account can enter, with their names, and those it enters at once.
    Rooms {
        rooms: Vec<(String, String)>,
        autojoin: Vec<String>,
    },
    /// A message could not go out for want of a connection.
    Offline(String),
    /// The server's HTTP File Upload service, if it has one.
    UploadService(Option<String>),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReplyMeta {
    pub id: String,
    pub to: Option<String>,
    pub fallback: Option<String>,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Failure {
    /// The server showed a certificate other than the pinned one: its SHA-256.
    Certificate(String),
    /// The server refused the user name or password.
    Auth,
    /// The server could not be reached, or the account is not valid.
    Network(String),
}

impl Worker {
    /// Signs in with the saved password, or asks for the sign-in form.
    pub(super) fn start_xmpp(&mut self) {
        if let Some(groups) = self
            .archive
            .meta(GROUPS_META)
            .ok()
            .flatten()
            .and_then(|json| serde_json::from_str(&json).ok())
        {
            self.emit(Event::XmppGroups(groups));
        }
        let Some(state) = &self.xmpp else {
            return;
        };
        let account = state.account.clone();
        if account.jid.trim().is_empty() || account.pinned_sha256.is_none() {
            self.ask_xmpp_sign_in();
            return;
        }
        match crate::archive::xmpp_password(&self.dirs.archive_db()) {
            Ok(Some(password)) => self.connect_xmpp(account, password),
            Ok(None) => self.ask_xmpp_sign_in(),
            Err(error) => self.set_status(LinkStatus::Failed(format!("{error:#}"))),
        }
    }

    fn ask_xmpp_sign_in(&mut self) {
        self.set_status(LinkStatus::Unlinked {
            qr: None,
            pair_code: None,
            pairing_phone: None,
        });
    }

    fn connect_xmpp(&mut self, account: XmppAccount, password: String) {
        self.stop_xmpp();
        let Some(state) = self.xmpp.as_mut() else {
            return;
        };
        state.generation += 1;
        state.account = account.clone();
        let (out, requests) = mpsc::unbounded_channel();
        state.out = Some(out);
        let generation = state.generation;
        self.set_status(LinkStatus::Connecting);
        tokio::spawn(session(
            generation,
            account,
            password,
            self.commands.clone(),
            requests,
        ));
    }

    pub(super) fn stop_xmpp(&mut self) {
        if let Some(state) = self.xmpp.as_mut()
            && let Some(out) = state.out.take()
        {
            let _ = out.send(Out::End);
        }
    }

    fn forget_xmpp_password(&mut self) {
        if let Err(error) = crate::archive::forget_xmpp_password(&self.dirs.archive_db()) {
            log::warn!("could not delete the saved password: {error:#}");
        }
    }

    /// Takes the commands an Openfire/Spark account answers itself. The rest
    /// go back to the worker's own handling, which works without WhatsApp.
    pub(super) fn xmpp_command(&mut self, command: Command) -> Option<Command> {
        match command {
            Command::XmppLogin { account, password } => {
                if let Some(state) = self.xmpp.as_mut() {
                    state.unsaved_password = Some(password.0.clone());
                }
                self.connect_xmpp(account, password.0);
            }
            Command::XmppIncoming {
                generation,
                incoming,
            } => {
                if self
                    .xmpp
                    .as_ref()
                    .is_some_and(|state| state.generation == generation)
                {
                    self.xmpp_incoming(*incoming);
                }
            }
            Command::SendText {
                chat,
                text,
                quoting,
                ..
            } => self.xmpp_send_text(chat, text, quoting, false),
            Command::LoadChat { chat, before } => {
                if is_room(&chat) {
                    self.ask_xmpp(Out::Join { room: chat.clone() });
                }
                return Some(Command::LoadChat { chat, before });
            }
            Command::XmppBroadcast { to, text, alert } => {
                for chat in to.into_iter().filter(|chat| !is_room(chat)) {
                    if alert {
                        // An alert pops up on the other side and is not kept in the chat.
                        let Ok(jid) = BareJid::new(&chat) else {
                            continue;
                        };
                        let stanza =
                            XmppMessage::new_with_type(MessageType::Headline, Some(Jid::from(jid)))
                                .with_body(Lang::new(), text.clone());
                        self.ask_xmpp(Out::Raw(stanza.into()));
                    } else {
                        self.xmpp_send_text(chat, text.clone(), None, false);
                    }
                }
            }
            Command::XmppAttention { chat } => {
                if !is_room(&chat) {
                    let sent = BareJid::new(&chat).ok().is_some_and(|jid| {
                        let mut stanza =
                            XmppMessage::new_with_type(MessageType::Headline, Some(Jid::from(jid)));
                        stanza.id = Some(Id(new_id()));
                        stanza
                            .payloads
                            .push(Element::builder("attention", NS_ATTENTION).build());
                        stanza
                            .payloads
                            .push(Element::builder("buzz", NS_SPARK_BUZZ).build());
                        self.ask_xmpp(Out::Raw(stanza.into()))
                    });
                    if !sent {
                        self.emit(Event::Error(
                            crate::i18n::gettext(
                                self.locale,
                                "Could not send: this account is offline.",
                            )
                            .into_owned(),
                        ));
                    }
                }
            }
            Command::React { .. } => {}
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
            } => self.xmpp_forward(from_chat, messages, to_chats),
            Command::Composing { chat, composing } => {
                if !is_room(&chat)
                    && let Ok(to) = BareJid::new(&chat)
                {
                    let state = if composing {
                        ChatState::Composing
                    } else {
                        ChatState::Paused
                    };
                    let stanza = XmppMessage::chat(Some(Jid::from(to))).with_payload(state);
                    self.ask_xmpp(Out::Raw(stanza.into()));
                }
            }
            Command::SendFiles {
                chat,
                paths,
                caption,
                quoting,
                ..
            } => self.xmpp_send_files(chat, paths, caption, quoting, false),
            Command::SendImage {
                chat,
                width,
                height,
                rgba,
                caption,
                quoting,
                ..
            } => {
                // A pasted picture goes up as a PNG file.
                let path = self
                    .dirs
                    .media_cache_dir()
                    .join(format!("pasted-{}.png", new_id()));
                let saved = std::fs::create_dir_all(self.dirs.media_cache_dir())
                    .map_err(|error| error.to_string())
                    .and_then(|()| {
                        image::RgbaImage::from_raw(width, height, rgba)
                            .ok_or_else(|| "the pasted picture is damaged".to_owned())?
                            .save(&path)
                            .map_err(|error| error.to_string())
                    });
                match saved {
                    Ok(()) => self.xmpp_send_files(chat, vec![path], caption, quoting, false),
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
            } => match self.archive.meta(&file_key(&chat, &message)).ok().flatten() {
                Some(url) => self.xmpp_download(chat, message, card, url, manual),
                None => {
                    return Some(Command::Download {
                        manual,
                        card,
                        chat,
                        message,
                    });
                }
            },
            Command::Reconnect | Command::Relink => self.start_xmpp(),
            Command::Unlink => {
                self.stop_xmpp();
                self.forget_xmpp_password();
                self.ask_xmpp_sign_in();
            }
            Command::RemoveAccount => {
                self.stop_xmpp();
                self.forget_xmpp_password();
                self.emit(Event::AccountRemoved);
            }
            // There is no phone to ask: what is here is all there is, and an
            // answer that is not silent stops the window from asking again.
            Command::FetchOlder { chat, .. } => self.emit(Event::OlderFetched {
                chat,
                more: false,
                silent: false,
            }),
            Command::MarkRead { chat, .. } => {
                let _ = self.archive.mark_read(&chat);
                self.emit_chat(&chat);
            }
            other => return Some(other),
        }
        None
    }

    fn xmpp_incoming(&mut self, incoming: Incoming) {
        match incoming {
            Incoming::Online { jid } => {
                if let Some(password) = self
                    .xmpp
                    .as_mut()
                    .and_then(|state| state.unsaved_password.take())
                    && let Err(error) =
                        crate::archive::set_xmpp_password(&self.dirs.archive_db(), &password)
                {
                    self.emit(Event::Error(format!("{error:#}")));
                }
                for key in ["me_pn", "me_name"] {
                    let _ = self.archive.set_meta(key, &jid);
                }
                self.find_upload_service(&jid);
                self.find_rooms(&jid);
                self.me_pn = Some(jid.clone());
                self.me_name = Some(jid);
                self.emit(self.me_event());
                self.set_status(LinkStatus::Connected);
            }
            Incoming::Failed(failure) => {
                // A failure while the form is open is the form's to show.
                let typed = self
                    .xmpp
                    .as_mut()
                    .map(|state| {
                        state.out = None;
                        state.unsaved_password.take().is_some()
                    })
                    .unwrap_or_default();
                match failure {
                    Failure::Certificate(sha256) => {
                        self.emit(Event::XmppCertificate { sha256 });
                        self.ask_xmpp_sign_in();
                    }
                    Failure::Auth => self.set_status(LinkStatus::Failed(
                        "The server refused this user name or password.".to_owned(),
                    )),
                    Failure::Network(reason) if typed => {
                        self.set_status(LinkStatus::Failed(format!("Could not sign in: {reason}")))
                    }
                    Failure::Network(reason) => {
                        self.set_status(LinkStatus::Disconnected { reason });
                        let commands = self.commands.clone();
                        tokio::spawn(async move {
                            tokio::time::sleep(RETRY_AFTER).await;
                            let _ = commands.send(Command::Reconnect);
                        });
                    }
                }
            }
            Incoming::Roster(contacts) => {
                let mut groups = Vec::with_capacity(contacts.len());
                for (contact, filed) in contacts {
                    let _ = self.archive.upsert_contact(&contact);
                    groups.push((contact.id.clone(), filed));
                    self.contacts.insert(contact.id.clone(), contact);
                }
                self.emit(Event::Contacts(self.contacts.values().cloned().collect()));
                // Kept so the contact list has its groups before the next sign-in.
                if let Ok(json) = serde_json::to_string(&groups) {
                    let _ = self.archive.set_meta(GROUPS_META, &json);
                }
                self.emit(Event::XmppGroups(groups));
            }
            Incoming::Message {
                chat,
                id,
                body,
                timestamp,
                file,
                member,
                reply,
            } => {
                let content = match file {
                    Some(url) => {
                        let _ = self.archive.set_meta(&file_key(&chat, &id), &url);
                        let name = file_name(&url);
                        // A body that only repeats the address says nothing more.
                        let caption =
                            Some(body).filter(|body| body.trim() != url && !body.trim().is_empty());
                        file_content(media(&name, 0, None), name, caption)
                    }
                    None => Content::text(body),
                };
                // In a room the sender is a member, named by their nickname.
                let (sender, sender_name, from_me) = match member {
                    Some((_, _, true)) => (self.me(), None, true),
                    Some((address, nick, false)) => (address, Some(nick), false),
                    None => (chat.clone(), None, false),
                };
                let quoted = reply.and_then(|reply| self.xmpp_incoming_quote(&chat, reply));
                let message = Message {
                    id,
                    chat: chat.clone(),
                    sender,
                    sender_name,
                    from_me,
                    timestamp,
                    history_order: None,
                    content,
                    status: if from_me {
                        Delivery::Sent
                    } else {
                        Delivery::None
                    },
                    delivered_at: None,
                    read_at: None,
                    quoted,
                    reactions: Vec::new(),
                    edited: false,
                    mentions: Vec::new(),
                    forwarded: false,
                    thumbnail: None,
                };
                self.store_message(message, None, None);
            }
            Incoming::Attention { chat } => {
                let _ = self.archive.ensure_chat(&chat, "");
                self.emit_chat(&chat);
                self.emit(Event::Attention { chat });
            }
            Incoming::UploadService(service) => {
                if let Some(state) = self.xmpp.as_mut() {
                    state.upload = service;
                }
            }
            Incoming::Presence { id, online } => self.emit(Event::Presence {
                id,
                online,
                last_seen: None,
            }),
            Incoming::Delivered { chat, id } => {
                let _ =
                    self.archive
                        .set_status(&chat, &id, Delivery::Delivered, crate::util::now());
                self.emit_message(&chat, &id);
                self.emit_chat(&chat);
            }
            Incoming::Typing { chat, active } => self.emit(Event::Typing {
                chat: chat.clone(),
                sender: chat,
                activity: active.then_some(crate::model::ChatActivity::Typing),
            }),
            Incoming::Rooms { rooms, autojoin } => {
                for (room, name) in rooms {
                    let contact = Contact {
                        id: room,
                        full_name: Some(name),
                        first_name: None,
                        push_name: None,
                    };
                    let _ = self.archive.upsert_contact(&contact);
                    self.contacts.insert(contact.id.clone(), contact);
                }
                self.emit(Event::Contacts(self.contacts.values().cloned().collect()));
                for room in autojoin {
                    self.ask_xmpp(Out::Join { room });
                }
            }
            Incoming::Offline(reason) => {
                if matches!(self.status, LinkStatus::Connected) {
                    self.set_status(LinkStatus::Disconnected { reason });
                }
            }
        }
    }

    fn xmpp_send_text(
        &mut self,
        chat: ChatId,
        text: String,
        quoting: Option<crate::model::ReplyTarget>,
        forwarded: bool,
    ) {
        let out = self.xmpp.as_ref().and_then(|state| state.out.clone());
        let (Some(out), Ok(to)) = (out, BareJid::new(&chat)) else {
            self.refuse(chat, quoting, Unsent::Text(text), Refusal::Offline);
            return;
        };
        let quote = self.xmpp_outgoing_quote(&chat, quoting.as_ref());
        let (wire_body, reply_elements, quoted) = match quote {
            Some((quoted, fallback, elements)) => {
                (format!("{fallback}{text}"), elements, Some(quoted))
            }
            None => (text.clone(), Vec::new(), None),
        };
        let id = new_id();
        let room = is_room(&chat);
        if room {
            self.ask_xmpp(Out::Join { room: chat.clone() });
        }
        let mut stanza = if room {
            XmppMessage::new_with_type(MessageType::Groupchat, Some(Jid::from(to)))
                .with_body(Lang::new(), wire_body)
        } else {
            // Asks for a delivery receipt, which marks the message delivered.
            XmppMessage::chat(Some(Jid::from(to)))
                .with_body(Lang::new(), wire_body)
                .with_payload(ReceiptRequest)
        };
        stanza.payloads.extend(reply_elements);
        stanza.id = Some(Id(id.clone()));
        let row = Message {
            id: id.clone(),
            chat: chat.clone(),
            sender: self.me(),
            sender_name: None,
            from_me: true,
            timestamp: crate::util::now(),
            history_order: None,
            content: Content::text(text),
            status: Delivery::Pending,
            delivered_at: None,
            read_at: None,
            quoted,
            reactions: Vec::new(),
            edited: false,
            mentions: Vec::new(),
            forwarded,
            thumbnail: None,
        };
        self.store_message(row, None, None);
        // XMPP has no server ack to wait for: `Command::Sent` settles it.
        self.awaiting_ack.remove(&id);
        let _ = out.send(Out::Send {
            stanza: stanza.into(),
            chat,
            id,
        });
    }

    fn xmpp_outgoing_quote(
        &self,
        chat: &str,
        quoting: Option<&crate::model::ReplyTarget>,
    ) -> Option<(Quoted, String, Vec<Element>)> {
        let target = quoting?;
        let source = target.source_chat(chat);
        let row = self.archive.message(source, &target.id).ok()??;
        if matches!(row.content, Content::Revoked) {
            return None;
        }
        let summary = row.content.summary();
        let wire_author = if row.from_me {
            self.me_name
                .clone()
                .filter(|name| !name.trim().is_empty())
                .unwrap_or_else(|| self.me())
        } else {
            row.sender_name
                .clone()
                .or_else(|| self.name_for(&row.sender))
                .unwrap_or_else(|| row.sender.clone())
        };
        let one_line = summary.split_whitespace().collect::<Vec<_>>().join(" ");
        let fallback = format!("> {wire_author}: {one_line}\n");
        let end = fallback.chars().count();
        let elements = reply_elements(&row.id, &row.sender, end);
        let shown = Quoted {
            labelled: Some(row.content.labelled()),
            chat: (source != chat).then(|| source.to_owned()),
            mentions: row.mentions.clone(),
            id: row.id,
            sender_name: if row.from_me {
                Some("You".to_owned())
            } else {
                row.sender_name
                    .clone()
                    .or_else(|| self.name_for(&row.sender))
            },
            sender: row.sender,
            summary,
        };
        Some((shown, fallback, elements))
    }

    fn xmpp_incoming_quote(&self, chat: &str, reply: ReplyMeta) -> Option<Quoted> {
        if let Some(target) = self.archive.message(chat, &reply.id).ok().flatten() {
            return Some(Quoted {
                labelled: Some(target.content.labelled()),
                chat: None,
                mentions: target.mentions,
                id: target.id,
                sender_name: if target.from_me {
                    Some("You".to_owned())
                } else {
                    target.sender_name.or_else(|| self.name_for(&target.sender))
                },
                sender: target.sender,
                summary: target.content.summary(),
            });
        }
        let summary = reply.fallback.filter(|text| !text.trim().is_empty())?;
        let sender = reply
            .to
            .filter(|to| !to.trim().is_empty())
            .unwrap_or_else(|| chat.to_owned());
        let from_me = sender == self.me()
            || sender
                .split('/')
                .next()
                .is_some_and(|bare| bare == self.me());
        Some(Quoted {
            labelled: Some(false),
            chat: None,
            mentions: Vec::new(),
            id: reply.id,
            sender_name: if from_me {
                Some("You".to_owned())
            } else {
                self.name_for(&sender)
            },
            sender,
            summary,
        })
    }

    fn xmpp_forward(&mut self, from_chat: ChatId, messages: Vec<String>, to_chats: Vec<ChatId>) {
        if to_chats.len() > crate::model::FORWARD_LIMIT {
            self.emit(Event::Error(
                crate::i18n::gettext(
                    self.locale,
                    "Messages can be forwarded to up to {limit} chats at once",
                )
                .replace("{limit}", &crate::model::FORWARD_LIMIT.to_string()),
            ));
            return;
        }
        let cache = self.dirs.media_cache_dir();
        for to_chat in to_chats {
            for message_id in &messages {
                let Some(row) = self.archive.message(&from_chat, message_id).ok().flatten() else {
                    continue;
                };
                let forwarded = !row.from_me;
                if let Some(source) = row
                    .content
                    .media()
                    .and_then(|media| media.path.as_deref())
                    .filter(|path| path.exists())
                {
                    let name = forwarded_file_name(&row.content, source);
                    let path = stage_forwarded_file(&cache, source, &name)
                        .unwrap_or_else(|_| source.to_path_buf());
                    let caption = forwarded_caption(&row.content);
                    self.xmpp_send_files(to_chat.clone(), vec![path], caption, None, forwarded);
                } else if let Some(url) = self
                    .archive
                    .meta(&file_key(&from_chat, message_id))
                    .ok()
                    .flatten()
                {
                    let caption = forwarded_caption(&row.content);
                    self.xmpp_forward_oob(&to_chat, &url, caption, forwarded);
                } else if let Some(text) = forwarded_text(&row) {
                    self.xmpp_send_text(to_chat.clone(), text, None, forwarded);
                }
            }
        }
    }

    fn xmpp_forward_oob(
        &mut self,
        chat: &str,
        url: &str,
        caption: Option<String>,
        forwarded: bool,
    ) {
        let out = self.xmpp.as_ref().and_then(|state| state.out.clone());
        let (Some(out), Ok(to)) = (out, BareJid::new(chat)) else {
            self.refuse(
                chat.to_owned(),
                None,
                Unsent::Text(String::new()),
                Refusal::Offline,
            );
            return;
        };
        if let Some(caption) = caption {
            self.xmpp_send_text(chat.to_owned(), caption, None, forwarded);
        }
        let id = new_id();
        let room = is_room(chat);
        if room {
            self.ask_xmpp(Out::Join {
                room: chat.to_owned(),
            });
        }
        let mut stanza = if room {
            XmppMessage::new_with_type(MessageType::Groupchat, Some(Jid::from(to)))
        } else {
            XmppMessage::chat(Some(Jid::from(to))).with_payload(ReceiptRequest)
        }
        .with_body(Lang::new(), url.to_owned())
        .with_payload(Oob {
            url: url.to_owned(),
            desc: None,
        });
        stanza.id = Some(Id(id.clone()));
        let _ = self.archive.set_meta(&file_key(chat, &id), url);
        let name = file_name(url);
        let row = Message {
            id: id.clone(),
            chat: chat.to_owned(),
            sender: self.me(),
            sender_name: None,
            from_me: true,
            timestamp: crate::util::now(),
            history_order: None,
            content: file_content(media(&name, 0, None), name, None),
            status: Delivery::Pending,
            delivered_at: None,
            read_at: None,
            quoted: None,
            reactions: Vec::new(),
            edited: false,
            mentions: Vec::new(),
            forwarded,
            thumbnail: None,
        };
        self.store_message(row, None, None);
        self.awaiting_ack.remove(&id);
        let _ = out.send(Out::Send {
            stanza: stanza.into(),
            chat: chat.to_owned(),
            id,
        });
    }
}

impl Worker {
    /// Looks for the server's HTTP File Upload service in the background.
    fn find_upload_service(&self, jid: &str) {
        let Some(state) = &self.xmpp else {
            return;
        };
        let (Some(out), Ok(domain)) = (state.out.clone(), BareJid::new(jid)) else {
            return;
        };
        let domain = Jid::from(domain.domain().to_owned());
        let commands = self.commands.clone();
        let generation = state.generation;
        tokio::spawn(async move {
            let service = upload_service(&out, domain).await;
            if service.is_none() {
                log::info!("xmpp: the server offers no HTTP File Upload");
            }
            let _ = commands.send(Command::XmppIncoming {
                generation,
                incoming: Box::new(Incoming::UploadService(service)),
            });
        });
    }

    /// Files each path as a message and sends it through the server's HTTP
    /// File Upload, the caption first as its own text.
    fn xmpp_send_files(
        &mut self,
        chat: ChatId,
        paths: Vec<PathBuf>,
        caption: Option<String>,
        mut quoting: Option<crate::model::ReplyTarget>,
        forwarded: bool,
    ) {
        let state = self.xmpp.as_ref();
        let out = state.and_then(|state| state.out.clone());
        let service = state.and_then(|state| state.upload.clone());
        let (Some(out), Ok(to)) = (out, BareJid::new(&chat)) else {
            self.refuse(chat, quoting, Unsent::Text(String::new()), Refusal::Offline);
            return;
        };
        let Some(service) = service else {
            self.emit(Event::Error(
                crate::i18n::gettext(
                    self.locale,
                    "Not sent: this Openfire server does not offer file upload",
                )
                .into_owned(),
            ));
            return;
        };
        if is_room(&chat) {
            self.ask_xmpp(Out::Join { room: chat.clone() });
        }
        if let Some(caption) = caption.filter(|caption| !caption.trim().is_empty()) {
            self.xmpp_send_text(chat.clone(), caption, quoting.take(), forwarded);
        }
        for path in paths {
            let quote = self.xmpp_outgoing_quote(&chat, quoting.take().as_ref());
            let (quoted, reply_elements, fallback) = match quote {
                Some((quoted, fallback, elements)) => (Some(quoted), elements, Some(fallback)),
                None => (None, Vec::new(), None),
            };
            let id = new_id();
            let name = path
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_else(|| "file".to_owned());
            let size = std::fs::metadata(&path).map(|meta| meta.len()).unwrap_or(0);
            let row = Message {
                id: id.clone(),
                chat: chat.clone(),
                sender: self.me(),
                sender_name: None,
                from_me: true,
                timestamp: crate::util::now(),
                history_order: None,
                content: file_content(media(&name, size, Some(path.clone())), name.clone(), None),
                status: Delivery::Pending,
                delivered_at: None,
                read_at: None,
                quoted,
                reactions: Vec::new(),
                edited: false,
                mentions: Vec::new(),
                forwarded,
                thumbnail: None,
            };
            self.store_message(row, None, None);
            self.awaiting_ack.remove(&id);
            tokio::spawn(upload(
                out.clone(),
                self.commands.clone(),
                service.clone(),
                Jid::from(to.clone()),
                chat.clone(),
                id,
                path,
                name,
                fallback,
                reply_elements,
            ));
        }
    }

    /// Fetches a file a contact sent into the media cache.
    fn xmpp_download(
        &mut self,
        chat: ChatId,
        id: String,
        card: Option<usize>,
        url: String,
        manual: bool,
    ) {
        let dir = self.dirs.media_cache_dir();
        let path = dir.join(format!("{id}-{}", file_name(&url)));
        let commands = self.commands.clone();
        tokio::task::spawn_blocking(move || {
            let result = (|| {
                std::fs::create_dir_all(&dir).map_err(|error| error.to_string())?;
                let response = ureq::get(&url).call().map_err(|error| error.to_string())?;
                // Automatic downloads stop at the limit WhatsApp's follow.
                let limit = if manual {
                    u64::MAX
                } else {
                    crate::model::ATTACHMENT_DOWNLOAD_LIMIT
                };
                let mut body = response.into_body().into_reader().take(limit);
                let mut file = std::fs::File::create(&path).map_err(|error| error.to_string())?;
                let copied =
                    std::io::copy(&mut body, &mut file).map_err(|error| error.to_string())?;
                if copied == limit {
                    drop(file);
                    let _ = std::fs::remove_file(&path);
                    return Err("too large to download automatically".to_owned());
                }
                Ok(path)
            })();
            let _ = commands.send(Command::Downloaded {
                card,
                chat,
                id,
                result,
            });
        });
    }
}

/// Whether a chat is a room on the server's conference service.
fn is_room(chat: &str) -> bool {
    chat.rsplit('@')
        .next()
        .is_some_and(|domain| domain.starts_with("conference."))
}

impl Worker {
    fn ask_xmpp(&self, request: Out) -> bool {
        self.xmpp
            .as_ref()
            .and_then(|state| state.out.as_ref())
            .is_some_and(|out| out.send(request).is_ok())
    }

    /// Lists the rooms: the bookmarked ones, entered at once when marked so,
    /// and the public ones on the conference service.
    fn find_rooms(&self, jid: &str) {
        let Some(state) = &self.xmpp else {
            return;
        };
        let (Some(out), Ok(me)) = (state.out.clone(), BareJid::new(jid)) else {
            return;
        };
        let commands = self.commands.clone();
        let generation = state.generation;
        tokio::spawn(async move {
            let mut rooms: Vec<(String, String)> = Vec::new();
            let mut autojoin = Vec::new();
            let request: Element =
                "<query xmlns='jabber:iq:private'><storage xmlns='storage:bookmarks'/></query>"
                    .parse()
                    .expect("a fixed request");
            if let Ok(Some(query)) = ask(&out, Jid::from(me.clone()), IqRequest::Get(request)).await
                && let Some(storage) = query.get_child("storage", "storage:bookmarks")
            {
                for conference in storage
                    .children()
                    .filter(|child| child.name() == "conference")
                {
                    let Some(room) = conference.attr("jid") else {
                        continue;
                    };
                    let name = conference.attr("name").unwrap_or(room).to_owned();
                    if matches!(conference.attr("autojoin"), Some("true" | "1")) {
                        autojoin.push(room.to_owned());
                    }
                    rooms.push((room.to_owned(), name));
                }
            }
            let service = format!("conference.{}", me.domain());
            if let Ok(service) = Jid::new(&service)
                && let Ok(Some(items)) = ask(
                    &out,
                    service,
                    IqRequest::Get(
                        DiscoItemsQuery {
                            node: None,
                            rsm: None,
                        }
                        .into(),
                    ),
                )
                .await
                && let Ok(items) = DiscoItemsResult::try_from(items)
            {
                for item in items.items {
                    let room = item.jid.to_string();
                    if !rooms.iter().any(|(known, _)| *known == room) {
                        let name = item
                            .name
                            .unwrap_or_else(|| room.split('@').next().unwrap_or(&room).to_owned());
                        rooms.push((room, name));
                    }
                }
            }
            let _ = commands.send(Command::XmppIncoming {
                generation,
                incoming: Box::new(Incoming::Rooms { rooms, autojoin }),
            });
        });
    }
}

/// The archive meta key holding the address of a file a message carries.
fn file_key(chat: &str, id: &str) -> String {
    format!("xmpp_file:{chat}:{id}")
}

/// A name safe to put a file under, whatever the sender called it.
pub(super) fn safe_name(name: &str) -> String {
    file_name(name)
}

/// The file name at the end of an address, without its query.
fn file_name(url: &str) -> String {
    let path = url.split(['?', '#']).next().unwrap_or(url);
    let name = path.rsplit('/').next().unwrap_or_default();
    let name: String = name
        .chars()
        .filter(|ch| !matches!(ch, '\\' | ':' | '*' | '"' | '<' | '>' | '|'))
        .collect();
    if name.trim().is_empty() {
        "file".to_owned()
    } else {
        name
    }
}

pub(super) fn media(name: &str, size: u64, path: Option<PathBuf>) -> Media {
    Media {
        mime: mime_guess2::from_path(name)
            .first_or_octet_stream()
            .to_string(),
        size,
        width: None,
        height: None,
        album: None,
        path,
        state: Default::default(),
    }
}

/// A picture as an image, anything else as a document.
pub(super) fn file_content(media: Media, file_name: String, caption: Option<String>) -> Content {
    if media.mime.starts_with("image/") {
        Content::Image {
            caption,
            media,
            motion: None,
        }
    } else {
        Content::Document {
            media,
            file_name,
            caption,
            pages: None,
        }
    }
}

/// The clean file name a forwarded attachment should carry at its destination.
pub(crate) fn forwarded_file_name(content: &Content, source: &std::path::Path) -> String {
    if let Content::Document { file_name, .. } = content
        && !file_name.trim().is_empty()
    {
        return safe_name(file_name);
    }
    source
        .file_name()
        .map(|name| safe_name(&name.to_string_lossy()))
        .unwrap_or_else(|| "file".to_owned())
}

/// Any caption a forwarded media message carries.
pub(crate) fn forwarded_caption(content: &Content) -> Option<String> {
    match content {
        Content::Image { caption, .. }
        | Content::Video { caption, .. }
        | Content::Document { caption, .. } => {
            caption.clone().filter(|text| !text.trim().is_empty())
        }
        _ => None,
    }
}

/// Copies a local attachment into a fresh subfolder of `cache_dir` so the
/// destination account owns its own copy under its original file name.
pub(crate) fn stage_forwarded_file(
    cache_dir: &std::path::Path,
    source: &std::path::Path,
    clean_name: &str,
) -> io::Result<PathBuf> {
    let folder = cache_dir.join(format!("forwarded-{}", new_id()));
    std::fs::create_dir_all(&folder)?;
    let target = folder.join(safe_name(clean_name));
    std::fs::copy(source, &target)?;
    Ok(target)
}

/// Readable text for forwarding a non-file message to any network.
pub(crate) fn forwarded_text(message: &Message) -> Option<String> {
    match &message.content {
        Content::Text { text, .. } | Content::Interactive { text, .. } => {
            (!text.trim().is_empty()).then(|| text.clone())
        }
        Content::Location {
            latitude,
            longitude,
            name,
            address,
        } => {
            let mut lines = Vec::new();
            if let Some(name) = name.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                lines.push(name.to_owned());
            }
            if let Some(addr) = address.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                lines.push(addr.to_owned());
            }
            lines.push(format!("https://maps.google.com/?q={latitude},{longitude}"));
            Some(lines.join("\n"))
        }
        Content::LiveLocation {
            latitude,
            longitude,
            ..
        } => Some(format!("https://maps.google.com/?q={latitude},{longitude}")),
        Content::Contact {
            display_name,
            vcard,
        } => {
            let mut lines = vec![display_name.clone()];
            for line in vcard.lines() {
                if let Some((_, value)) = line.split_once(':') {
                    let upper = line.to_ascii_uppercase();
                    if upper.starts_with("TEL") || upper.starts_with("EMAIL") {
                        let trimmed = value.trim();
                        if !trimmed.is_empty() && !lines.iter().any(|known| known == trimmed) {
                            lines.push(trimmed.to_owned());
                        }
                    }
                }
            }
            Some(lines.join("\n"))
        }
        Content::Poll {
            question, options, ..
        } => {
            let mut lines = vec![question.clone()];
            for option in options {
                lines.push(format!("• {option}"));
            }
            Some(lines.join("\n"))
        }
        _ => None,
    }
}

fn has_attention(message: &XmppMessage) -> bool {
    message
        .payloads
        .iter()
        .any(|payload| payload.is("attention", NS_ATTENTION) || payload.is("buzz", NS_SPARK_BUZZ))
}

fn reply_elements(id: &str, to: &str, end: usize) -> Vec<Element> {
    use tokio_xmpp::minidom::rxml::NcName;
    let nc = |name: &'static str| NcName::try_from(name).expect("valid XML attribute name");
    let mut reply_el = Element::builder("reply", NS_REPLY).attr(nc("id"), id);
    if !to.is_empty() {
        reply_el = reply_el.attr(nc("to"), to);
    }
    let body_range = Element::builder("body", NS_FALLBACK)
        .attr(nc("start"), "0")
        .attr(nc("end"), end.to_string())
        .build();
    let fallback_el = Element::builder("fallback", NS_FALLBACK)
        .attr(nc("for"), NS_REPLY)
        .append(body_range)
        .build();
    vec![reply_el.build(), fallback_el]
}

fn extract_reply(message: &XmppMessage, body: String) -> (String, Option<ReplyMeta>) {
    let Some(reply_el) = message
        .payloads
        .iter()
        .find(|payload| payload.is("reply", NS_REPLY))
    else {
        return (body, None);
    };
    let Some(id) = reply_el
        .attr("id")
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .map(str::to_owned)
    else {
        return (body, None);
    };
    let to = reply_el
        .attr("to")
        .map(str::trim)
        .filter(|to| !to.is_empty())
        .map(str::to_owned);
    let fallback_end = message
        .payloads
        .iter()
        .find(|payload| {
            payload.is("fallback", NS_FALLBACK)
                && payload.attr("for").is_none_or(|ns| ns == NS_REPLY)
        })
        .and_then(|fallback| fallback.get_child("body", NS_FALLBACK))
        .filter(|range| range.attr("start").is_none_or(|start| start == "0"))
        .and_then(|range| range.attr("end")?.parse::<usize>().ok())
        .filter(|end| *end > 0);
    let (clean_body, fallback) = if let Some(end) = fallback_end {
        let byte_end = body
            .char_indices()
            .nth(end)
            .map_or(body.len(), |(idx, _)| idx);
        let prefix = &body[..byte_end];
        let rest = body[byte_end..]
            .strip_prefix("\r\n")
            .or_else(|| body[byte_end..].strip_prefix('\n'))
            .unwrap_or(&body[byte_end..])
            .to_owned();
        (rest, clean_quote_prefix(prefix))
    } else if body.starts_with('>') && body.contains('\n') {
        let mut quoted_lines = Vec::new();
        let mut rest_start = 0;
        for line in body.split_inclusive('\n') {
            if line.trim_start().starts_with('>') {
                quoted_lines.push(line);
                rest_start += line.len();
            } else {
                break;
            }
        }
        let prefix = quoted_lines.concat();
        (body[rest_start..].to_owned(), clean_quote_prefix(&prefix))
    } else {
        (body, None)
    };
    (clean_body, Some(ReplyMeta { id, to, fallback }))
}

fn clean_quote_prefix(prefix: &str) -> Option<String> {
    let joined: Vec<&str> = prefix
        .lines()
        .map(|line| line.trim_start().trim_start_matches('>').trim())
        .filter(|line| !line.is_empty())
        .collect();
    (!joined.is_empty()).then(|| joined.join(" "))
}

/// Asks through a session and waits for the answer.
async fn ask(
    out: &mpsc::UnboundedSender<Out>,
    to: Jid,
    request: IqRequest,
) -> Result<Option<Element>, String> {
    let (reply, answer) = tokio::sync::oneshot::channel();
    out.send(Out::Iq { to, request, reply })
        .map_err(|_| "no connection to the server".to_owned())?;
    answer
        .await
        .map_err(|_| "no connection to the server".to_owned())?
}

/// The first service the server lists that takes HTTP File Upload.
async fn upload_service(out: &mpsc::UnboundedSender<Out>, domain: Jid) -> Option<String> {
    let items = ask(
        out,
        domain,
        IqRequest::Get(
            DiscoItemsQuery {
                node: None,
                rsm: None,
            }
            .into(),
        ),
    )
    .await
    .ok()??;
    for item in DiscoItemsResult::try_from(items).ok()?.items {
        let Ok(Some(info)) = ask(
            out,
            item.jid.clone(),
            IqRequest::Get(DiscoInfoQuery { node: None }.into()),
        )
        .await
        else {
            continue;
        };
        if DiscoInfoResult::try_from(info).is_ok_and(|info| info.features.contains(ns::HTTP_UPLOAD))
        {
            return Some(item.jid.to_string());
        }
    }
    None
}

/// Uploads one file and sends its address, settling the filed message.
#[expect(clippy::too_many_arguments)]
async fn upload(
    out: mpsc::UnboundedSender<Out>,
    commands: mpsc::UnboundedSender<Command>,
    service: String,
    to: Jid,
    chat: ChatId,
    id: String,
    path: PathBuf,
    name: String,
    fallback: Option<String>,
    reply_elements: Vec<Element>,
) {
    let uploaded = async {
        // shortcut: the file is read whole; Openfire's upload limit is 50 MB, stream it if that grows.
        let bytes = tokio::fs::read(&path)
            .await
            .map_err(|error| format!("{}: {error}", path.display()))?;
        let mime = mime_guess2::from_path(&path)
            .first_or_octet_stream()
            .to_string();
        let service = Jid::new(&service).map_err(|error| error.to_string())?;
        let request = SlotRequest {
            filename: name,
            size: bytes.len() as u64,
            content_type: Some(mime.clone()),
        };
        let slot = ask(&out, service, IqRequest::Get(request.into()))
            .await?
            .ok_or_else(|| "the server gave no upload slot".to_owned())?;
        let slot = SlotResult::try_from(slot).map_err(|error| error.to_string())?;
        let address = slot.get.url.clone();
        tokio::task::spawn_blocking(move || {
            let mut request =
                ureq::put(slot.put.url.as_str()).header("Content-Type", mime.as_str());
            for header in &slot.put.headers {
                request = request.header(header.name.as_str(), header.value.as_str());
            }
            request
                .send(&bytes[..])
                .map(|_| ())
                .map_err(|error| error.to_string())
        })
        .await
        .map_err(|error| error.to_string())??;
        Ok::<String, String>(address)
    }
    .await;
    match uploaded {
        Ok(address) => {
            // The address is the body as well, so clients without XEP-0066 show a link.
            let body = match fallback {
                Some(prefix) => format!("{prefix}{address}"),
                None => address.clone(),
            };
            let mut stanza = if is_room(&chat) {
                XmppMessage::new_with_type(MessageType::Groupchat, Some(to))
            } else {
                XmppMessage::chat(Some(to)).with_payload(ReceiptRequest)
            }
            .with_body(Lang::new(), body)
            .with_payload(Oob {
                url: address,
                desc: None,
            });
            stanza.payloads.extend(reply_elements);
            stanza.id = Some(Id(id.clone()));
            let _ = out.send(Out::Send {
                stanza: stanza.into(),
                chat,
                id,
            });
        }
        Err(error) => {
            let _ = commands.send(Command::Sent {
                chat,
                id,
                error: Some(error),
            });
        }
    }
}

fn new_id() -> String {
    format!("{:016x}", rand::random::<u64>())
}

/// A certificate fingerprint as `AB:CD:…`, the way `openssl x509 -fingerprint` prints it.
pub fn fingerprint(der: &[u8]) -> String {
    Sha256::digest(der)
        .iter()
        .map(|byte| format!("{byte:02X}"))
        .collect::<Vec<_>>()
        .join(":")
}

/// A pasted or saved fingerprint in [`fingerprint`]'s form, whatever its
/// case and separators.
pub fn normalize_fingerprint(text: &str) -> String {
    let hex: Vec<char> = text
        .chars()
        .filter(char::is_ascii_hexdigit)
        .map(|digit| digit.to_ascii_uppercase())
        .collect();
    hex.chunks(2)
        .map(|pair| pair.iter().collect::<String>())
        .collect::<Vec<_>>()
        .join(":")
}

/// Runs one session until the worker ends it.
async fn session(
    generation: u64,
    account: XmppAccount,
    password: String,
    commands: mpsc::UnboundedSender<Command>,
    mut requests: mpsc::UnboundedReceiver<Out>,
) {
    let report = |incoming: Incoming| {
        let _ = commands.send(Command::XmppIncoming {
            generation,
            incoming: Box::new(incoming),
        });
    };
    let user = account.jid.trim();
    // A bare user name, as Spark asks for it, takes the domain the server names.
    let typed = if user.contains('@') {
        user.to_owned()
    } else {
        let (host, port) = account.address();
        match discover_domain(&host, port).await {
            Ok(domain) => format!("{user}@{domain}"),
            Err(error) => {
                report(Incoming::Failed(Failure::Network(error.to_string())));
                return;
            }
        }
    };
    let jid = match BareJid::new(&typed) {
        Ok(jid) if jid.node().is_some() => jid,
        _ => {
            report(Incoming::Failed(Failure::Network(format!(
                "\"{}\" is not a valid user (use name@server)",
                account.jid.trim()
            ))));
            return;
        }
    };
    let connector = match PinnedStartTls::new(&account) {
        Ok(connector) => connector,
        Err(error) => {
            report(Incoming::Failed(Failure::Network(error)));
            return;
        }
    };
    // tokio-xmpp retries a refused password forever and never says so: one
    // sign-in of our own first tells the person what went wrong.
    if let Err(failure) = sign_in_once(&connector, &jid, &password).await {
        report(Incoming::Failed(failure));
        return;
    }
    // Our nickname in rooms: the user name.
    let nick = jid
        .node()
        .map(|node| node.as_str().to_owned())
        .unwrap_or_default();
    let mut joined: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut client = Client::new_with_connector(jid, password, connector, Timeouts::default());
    loop {
        tokio::select! {
            event = client.next() => {
                let Some(event) = event else { break };
                match event {
                    XmppEvent::Online { bound_jid, .. } => {
                        // Every connection that was not resumed starts afresh, rooms included.
                        joined.clear();
                        report(Incoming::Online { jid: bound_jid.to_bare().to_string() });
                        let _ = client.send_stanza(Presence::available().into()).await;
                        let roster = client
                            .send_iq(None, IqRequest::Get(Roster { ver: None, items: Vec::new() }.into()))
                            .await;
                        let commands = commands.clone();
                        tokio::spawn(async move {
                            if let Ok(IqResponse::Result(Some(element))) = roster.await
                                && let Ok(roster) = Roster::try_from(element)
                            {
                                let contacts = roster.items.into_iter().map(|item| (
                                    Contact {
                                        id: item.jid.to_string(),
                                        full_name: item.name.filter(|name| !name.trim().is_empty()),
                                        first_name: None,
                                        push_name: None,
                                    },
                                    item.groups.into_iter().map(|group| group.0).collect(),
                                )).collect();
                                let _ = commands.send(Command::XmppIncoming {
                                    generation,
                                    incoming: Box::new(Incoming::Roster(contacts)),
                                });
                            }
                        });
                    }
                    XmppEvent::Stanza(stanza) => {
                        if let Some(reply) = received(stanza, &report, &nick) {
                            let _ = client.send_stanza(reply).await;
                        }
                    }
                    XmppEvent::Disconnected(error) => log::warn!("xmpp: {error}"),
                }
            }
            request = requests.recv() => match request {
                Some(Out::Send { stanza, chat, id }) => {
                    // shortcut: a message that times out offline is marked failed though the
                    // library may still send it after reconnecting; track the token once
                    // delivery receipts arrive.
                    let error = match tokio::time::timeout(SEND_PATIENCE, client.send_stanza(stanza)).await {
                        Ok(Ok(_)) => None,
                        Ok(Err(error)) => Some(error.to_string()),
                        Err(_) => Some("no connection to the server".to_owned()),
                    };
                    if error.is_some() {
                        report(Incoming::Offline("no connection to the server".to_owned()));
                    }
                    let _ = commands.send(Command::Sent { chat, id, error });
                }
                Some(Out::Raw(stanza)) => {
                    let _ = tokio::time::timeout(SEND_PATIENCE, client.send_stanza(stanza)).await;
                }
                Some(Out::Join { room }) => {
                    if joined.insert(room.clone())
                        && let Ok(seat) = Jid::new(&format!("{room}/{nick}"))
                    {
                        let mut presence = Presence::available();
                        presence.to = Some(seat);
                        presence.payloads.push(
                            Muc {
                                password: None,
                                history: Some(History::new().with_maxstanzas(50)),
                            }
                            .into(),
                        );
                        let _ = client.send_stanza(presence.into()).await;
                    }
                }
                Some(Out::Iq { to, request, reply }) => {
                    let answer = client.send_iq(Some(to), request).await;
                    tokio::spawn(async move {
                        let answer = match answer.await {
                            Ok(IqResponse::Result(payload)) => Ok(payload),
                            Ok(IqResponse::Error(error)) => Err(error
                                .texts
                                .values()
                                .next()
                                .cloned()
                                .unwrap_or_else(|| format!("{:?}", error.defined_condition))),
                            Err(error) => Err(format!("{error:?}")),
                        };
                        let _ = reply.send(answer);
                    });
                }
                Some(Out::End) | None => {
                    let _ = client.send_end().await;
                    break;
                }
            },
        }
    }
}

/// Reports what a stanza says, returning the reply it needs, if any.
fn received(stanza: Stanza, report: &dyn Fn(Incoming), nick: &str) -> Option<Stanza> {
    match stanza {
        Stanza::Message(mut message) => {
            let room = message.type_ == MessageType::Groupchat;
            let from = message.from.clone()?;
            let chat = from.to_bare().to_string();
            if !room
                && matches!(
                    message.type_,
                    MessageType::Headline | MessageType::Chat | MessageType::Normal
                )
                && has_attention(&message)
            {
                report(Incoming::Attention { chat });
                return None;
            }
            if !room && !matches!(message.type_, MessageType::Chat | MessageType::Normal) {
                return None;
            }
            if let Ok(Some(receipt)) = message.extract_payload::<Receipt>() {
                report(Incoming::Delivered {
                    chat,
                    id: receipt.id,
                });
                return None;
            }
            let state = message.extract_payload::<ChatState>().ok().flatten();
            let wants_receipt = message
                .extract_payload::<ReceiptRequest>()
                .ok()
                .flatten()
                .is_some();
            let file = message
                .extract_payload::<Oob>()
                .ok()
                .flatten()
                .map(|oob| oob.url)
                .filter(|url| url.starts_with("http://") || url.starts_with("https://"));
            let raw_body = message
                .get_best_body_cloned(Vec::new())
                .map(|(_, body)| body)
                .unwrap_or_default();
            let (body, reply) = extract_reply(&message, raw_body);
            if body.trim().is_empty() && file.is_none() {
                if let Some(state) = state
                    && !room
                {
                    report(Incoming::Typing {
                        chat,
                        active: matches!(state, ChatState::Composing),
                    });
                }
                return None;
            }
            // Messages kept while this account was offline carry when they were sent.
            let timestamp = message
                .extract_payload::<Delay>()
                .ok()
                .flatten()
                .map_or_else(crate::util::now, |delay| delay.stamp.0.timestamp());
            let id = message
                .id
                .as_ref()
                .map(|id| id.0.clone())
                .filter(|id| !id.is_empty())
                .unwrap_or_else(new_id);
            let member = room.then(|| {
                let member_nick = from
                    .resource()
                    .map(|resource| resource.as_str().to_owned())
                    .unwrap_or_default();
                let mine = member_nick == nick;
                (from.to_string(), member_nick, mine)
            });
            let receipt = (wants_receipt && !room).then(|| {
                XmppMessage::new(Some(from.clone()))
                    .with_payload(Receipt { id: id.clone() })
                    .into()
            });
            report(Incoming::Message {
                chat,
                id,
                body,
                timestamp,
                file,
                member,
                reply,
            });
            // XEP-0184: tell the sender it arrived.
            receipt
        }
        Stanza::Presence(presence) => {
            let from = presence.from.as_ref()?;
            // A room's occupants come and go; the room itself has no presence.
            if from.domain().as_str().starts_with("conference.") {
                return None;
            }
            let id = from.to_bare().to_string();
            let online = match presence.type_ {
                PresenceType::None => true,
                PresenceType::Unavailable => false,
                _ => return None,
            };
            report(Incoming::Presence { id, online });
            None
        }
        Stanza::Iq(iq) => answer(iq),
    }
}

/// Answers a request from the server: pings (Openfire drops a client that
/// does not answer them) and roster pushes are acknowledged, anything else
/// is refused, as XMPP requires.
fn answer(iq: Iq) -> Option<Stanza> {
    let (from, id, payload, get) = match iq {
        Iq::Get {
            from, id, payload, ..
        } => (from, id, payload, true),
        Iq::Set {
            from, id, payload, ..
        } => (from, id, payload, false),
        Iq::Result { .. } | Iq::Error { .. } => return None,
    };
    let known = if get {
        payload.is("ping", ns::PING)
    } else {
        payload.is("query", ns::ROSTER)
    };
    let reply = if known {
        Iq::Result {
            from: None,
            to: from,
            id,
            payload: None,
        }
    } else {
        Iq::Error {
            from: None,
            to: from,
            id,
            error: StanzaError::new(
                ErrorType::Cancel,
                DefinedCondition::ServiceUnavailable,
                "en",
                "Not supported",
            ),
            payload: None,
        }
    };
    Some(reply.into())
}

/// Signs in and out once, sorting a failure into what the person can fix.
async fn sign_in_once(
    connector: &PinnedStartTls,
    jid: &BareJid,
    password: &str,
) -> Result<(), Failure> {
    let full = Jid::from(jid.clone());
    let attempt = async {
        let (pending, binding) = connector
            .open(&full, ns::JABBER_CLIENT, Timeouts::default())
            .await?;
        let (features, stream) = pending.recv_features::<FallibleStreamElement>().await?;
        let credentials = Credentials::default()
            .with_username(jid.node().map(|node| node.as_str()).unwrap_or_default())
            .with_password(password)
            .with_channel_binding(binding);
        tokio_xmpp::client_login(stream, features.sasl_mechanisms, credentials).await?;
        Ok::<(), XmppError>(())
    };
    match tokio::time::timeout(SIGN_IN_PATIENCE, attempt).await {
        Ok(Ok(())) => Ok(()),
        Ok(Err(XmppError::Auth(_))) => Err(Failure::Auth),
        Ok(Err(error)) => match connector.unpinned_certificate() {
            Some(seen) => Err(Failure::Certificate(seen)),
            None => Err(Failure::Network(error.to_string())),
        },
        Err(_) => Err(Failure::Network(
            "the server did not answer in time".to_owned(),
        )),
    }
}

/// STARTTLS to a fixed host and port, trusting only the pinned certificate.
/// tokio-xmpp's own connectors check certificates against public roots, which
/// an Openfire with a self-signed (and possibly expired) certificate never passes.
#[derive(Clone, Debug)]
struct PinnedStartTls {
    host: String,
    port: u16,
    tls: Arc<rustls::ClientConfig>,
    pin: Option<String>,
    /// The fingerprint the server last showed.
    seen: Arc<StdMutex<Option<String>>>,
    /// When tokio-xmpp may connect again, shared by every clone the client
    /// keeps.
    pace: Arc<StdMutex<Pace>>,
}

/// A connection that lasted this long is a good one: the next connects at once.
const PACE_STABLE: std::time::Duration = std::time::Duration::from_secs(120);
/// The wait after a connection the server closed sooner, doubled each time.
const PACE_FIRST: std::time::Duration = std::time::Duration::from_secs(2);
/// The longest wait between connections.
const PACE_MOST: std::time::Duration = std::time::Duration::from_secs(120);

/// tokio-xmpp waits before reconnecting only when a connection fails. One the
/// server accepts and then closes (Openfire under load, a session it will not
/// keep) is opened again at once, and again: a few clients did that hundreds
/// of times a second, each with a TLS handshake and a login, and held the
/// server's processor. This spaces them as the library spaces failures.
#[derive(Debug, Default)]
struct Pace {
    /// When the latest connection started, or is due to.
    last: Option<std::time::Instant>,
    /// The wait now applied to a connection that ends early.
    delay: std::time::Duration,
}

impl Pace {
    /// How long to wait before a connection asked for at `now`.
    fn wait(&mut self, now: std::time::Instant) -> std::time::Duration {
        let wait = match self.last {
            None => std::time::Duration::ZERO,
            Some(last) if now.saturating_duration_since(last) >= PACE_STABLE => {
                self.delay = std::time::Duration::ZERO;
                std::time::Duration::ZERO
            }
            Some(last) => {
                self.delay = (self.delay * 2).clamp(PACE_FIRST, PACE_MOST);
                (last + self.delay).saturating_duration_since(now)
            }
        };
        self.last = Some(now + wait);
        wait
    }
}

impl PinnedStartTls {
    fn new(account: &XmppAccount) -> Result<Self, String> {
        let (host, port) = account.address();
        let pin = account.pinned_sha256.as_deref().map(normalize_fingerprint);
        let seen = Arc::new(StdMutex::new(None));
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let verifier = PinVerifier {
            pin: pin.clone(),
            seen: seen.clone(),
            provider: provider.clone(),
        };
        let tls = rustls::ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .map_err(|error| error.to_string())?
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(verifier))
            .with_no_client_auth();
        Ok(Self {
            host,
            port,
            tls: Arc::new(tls),
            pin,
            seen,
            pace: Arc::default(),
        })
    }

    /// The certificate the server showed, when it is not the pinned one.
    fn unpinned_certificate(&self) -> Option<String> {
        let seen = self.seen.lock().ok()?.clone()?;
        (self.pin.as_deref() != Some(seen.as_str())).then_some(seen)
    }
}

impl ServerConnector for PinnedStartTls {
    type Stream = BufStream<tokio_rustls::client::TlsStream<TcpStream>>;

    async fn connect(
        &self,
        jid: &Jid,
        ns: &'static str,
        timeouts: Timeouts,
    ) -> Result<(PendingFeaturesRecv<Self::Stream>, ChannelBinding), XmppError> {
        let wait = self
            .pace
            .lock()
            .map(|mut pace| pace.wait(std::time::Instant::now()))
            .unwrap_or(PACE_FIRST);
        if !wait.is_zero() {
            log::info!("xmpp: the last connection ended early; connecting again in {wait:?}");
            tokio::time::sleep(wait).await;
        }
        self.open(jid, ns, timeouts).await
    }
}

impl PinnedStartTls {
    /// Opens a connection at once, as the first sign-in does.
    async fn open(
        &self,
        jid: &Jid,
        ns: &'static str,
        timeouts: Timeouts,
    ) -> Result<
        (
            PendingFeaturesRecv<<Self as ServerConnector>::Stream>,
            ChannelBinding,
        ),
        XmppError,
    > {
        let domain = jid.domain().as_str().to_owned();
        let header = || StreamHeader {
            to: Some(Cow::Owned(domain.clone())),
            from: None,
            id: None,
        };
        // The plaintext part is read by hand: Openfire 5.1 sends `<limits/>`
        // twice before TLS, which tokio-xmpp's strict parser refuses.
        let mut tcp = TcpStream::connect((self.host.as_str(), self.port)).await?;
        tcp.write_all(
            format!(
                "<?xml version='1.0'?><stream:stream to='{domain}' version='1.0' \
                 xmlns='{ns}' xmlns:stream='http://etherx.jabber.org/streams'>"
            )
            .as_bytes(),
        )
        .await?;
        let features = read_until(&mut tcp, &["</stream:features>"]).await?;
        if let Some(server) = server_domain(&features)
            && server != domain
        {
            return Err(io::Error::other(format!(
                "the server's domain is \"{server}\": sign in as name@{server}"
            ))
            .into());
        }
        if !features.contains("urn:ietf:params:xml:ns:xmpp-tls") {
            return Err(ProtocolError::NoTls.into());
        }
        tcp.write_all(b"<starttls xmlns='urn:ietf:params:xml:ns:xmpp-tls'/>")
            .await?;
        if !read_until(&mut tcp, &["<proceed", "<failure"])
            .await?
            .contains("<proceed")
        {
            return Err(ProtocolError::NoTls.into());
        }
        let name = rustls::pki_types::ServerName::try_from(domain.clone())
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidInput, error))?;
        let tls = tokio_rustls::TlsConnector::from(self.tls.clone())
            .connect(name, tcp)
            .await?;
        Ok((
            initiate_stream(BufStream::new(tls), ns, header(), timeouts).await?,
            ChannelBinding::None,
        ))
    }
}

/// Reads the plaintext stream until one of `markers` has arrived. The server
/// sends nothing more until we answer, so nothing past the marker is lost.
async fn read_until(tcp: &mut TcpStream, markers: &[&str]) -> io::Result<String> {
    const LIMIT: usize = 64 * 1024;
    let mut data = Vec::new();
    let mut chunk = [0; 4096];
    loop {
        let read = tokio::time::timeout(SIGN_IN_PATIENCE, tcp.read(&mut chunk))
            .await
            .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "the server did not answer"))??;
        if read == 0 {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        data.extend_from_slice(&chunk[..read]);
        let text = String::from_utf8_lossy(&data);
        if markers.iter().any(|marker| text.contains(marker)) {
            return Ok(text.into_owned());
        }
        if data.len() > LIMIT {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "the server's answer is too long",
            ));
        }
    }
}

/// Asks the server at `host` for its XMPP domain, without signing in.
async fn discover_domain(host: &str, port: u16) -> io::Result<String> {
    if host.is_empty() || host.contains(['\'', '"', '<', '>', '&']) {
        return Err(io::Error::other(
            "type the server's address, or the user as name@domain",
        ));
    }
    let mut tcp = tokio::time::timeout(SIGN_IN_PATIENCE, TcpStream::connect((host, port)))
        .await
        .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "the server did not answer"))??;
    tcp.write_all(
        format!(
            "<?xml version='1.0'?><stream:stream to='{host}' version='1.0' \
             xmlns='jabber:client' xmlns:stream='http://etherx.jabber.org/streams'>"
        )
        .as_bytes(),
    )
    .await?;
    let opening = read_until(&mut tcp, &["<stream:features", "</stream:stream>"]).await?;
    server_domain(&opening)
        .map(str::to_owned)
        .ok_or_else(|| io::Error::other("the server did not name its domain"))
}

/// The domain the server's stream header names, its XMPP domain.
fn server_domain(opening: &str) -> Option<&str> {
    let header = &opening[opening.find("<stream:stream")?..];
    let header = &header[..header.find('>')?];
    let start = header.find(" from=")? + " from=".len();
    let quote = header[start..].chars().next()?;
    let value = &header[start + 1..];
    Some(&value[..value.find(quote)?])
}

/// Accepts exactly the pinned certificate, whatever its name or dates, and
/// still checks the handshake's signatures with it.
#[derive(Debug)]
struct PinVerifier {
    pin: Option<String>,
    seen: Arc<StdMutex<Option<String>>>,
    provider: Arc<rustls::crypto::CryptoProvider>,
}

impl rustls::client::danger::ServerCertVerifier for PinVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &rustls::pki_types::CertificateDer<'_>,
        _intermediates: &[rustls::pki_types::CertificateDer<'_>],
        _server_name: &rustls::pki_types::ServerName<'_>,
        _ocsp_response: &[u8],
        _now: rustls::pki_types::UnixTime,
    ) -> Result<rustls::client::danger::ServerCertVerified, rustls::Error> {
        let shown = fingerprint(end_entity.as_ref());
        if let Ok(mut seen) = self.seen.lock() {
            *seen = Some(shown.clone());
        }
        if self.pin.as_deref() == Some(shown.as_str()) {
            Ok(rustls::client::danger::ServerCertVerified::assertion())
        } else {
            Err(rustls::Error::InvalidCertificate(
                rustls::CertificateError::ApplicationVerificationFailure,
            ))
        }
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &rustls::pki_types::CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &rustls::pki_types::CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        self.provider
            .signature_verification_algorithms
            .supported_schemes()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fingerprints_read_the_way_openssl_prints_them() {
        assert_eq!(
            normalize_fingerprint("46:34:f6:9c b5-8d"),
            "46:34:F6:9C:B5:8D"
        );
        assert_eq!(fingerprint(b"").len(), 32 * 3 - 1);
        assert_eq!(normalize_fingerprint(&fingerprint(b"x")), fingerprint(b"x"));
    }

    #[test]
    fn the_server_is_trusted_only_with_its_pinned_certificate() {
        let pinned = |pin: Option<&str>| PinVerifier {
            pin: pin.map(normalize_fingerprint),
            seen: Arc::default(),
            provider: Arc::new(rustls::crypto::ring::default_provider()),
        };
        let cert = rustls::pki_types::CertificateDer::from(b"certificate".to_vec());
        let name = rustls::pki_types::ServerName::try_from("localhost").unwrap();
        let check = |verifier: &PinVerifier| {
            rustls::client::danger::ServerCertVerifier::verify_server_cert(
                verifier,
                &cert,
                &[],
                &name,
                &[],
                rustls::pki_types::UnixTime::now(),
            )
        };
        assert!(check(&pinned(Some(&fingerprint(b"certificate")))).is_ok());
        let other = pinned(Some(&fingerprint(b"another")));
        assert!(check(&other).is_err());
        assert_eq!(
            *other.seen.lock().unwrap(),
            Some(fingerprint(b"certificate"))
        );
        assert!(check(&pinned(None)).is_err());
    }

    #[test]
    fn a_sent_file_is_named_by_its_address_and_filed_by_its_kind() {
        assert_eq!(
            file_name("http://172.16.0.1:7070/httpfileupload/abc/relat%C3%B3rio.pdf?x=1"),
            "relat%C3%B3rio.pdf"
        );
        assert_eq!(file_name("http://host/"), "file");
        assert!(matches!(
            file_content(media("foto.png", 0, None), "foto.png".into(), None),
            Content::Image { .. }
        ));
        assert!(matches!(
            file_content(media("nota.pdf", 0, None), "nota.pdf".into(), None),
            Content::Document { .. }
        ));
    }

    #[test]
    fn a_file_link_arrives_as_a_file() {
        let mut message = XmppMessage::chat(None)
            .with_body(Lang::new(), "http://host/a.pdf".into())
            .with_payload(Oob {
                url: "http://host/a.pdf".into(),
                desc: None,
            });
        message.from = Some(Jid::new("ana@localhost/Spark").unwrap());
        let heard = std::cell::RefCell::new(Vec::new());
        received(
            message.into(),
            &|incoming| heard.borrow_mut().push(incoming),
            "me",
        );
        assert!(matches!(
            heard.into_inner().as_slice(),
            [Incoming::Message { file: Some(url), .. }] if url == "http://host/a.pdf"
        ));
    }

    #[test]
    fn the_server_names_its_domain_in_its_stream_header() {
        // As Openfire 5.1 answers, `<limits/>` twice included.
        let opening = "<?xml version=\"1.0\"?><stream:stream xmlns:stream=\"http://etherx.jabber.org/streams\"             from=\"localhost\" id=\"x\" version=\"1.0\"><stream:features><limits/><limits/></stream:features>";
        assert_eq!(server_domain(opening), Some("localhost"));
        assert_eq!(server_domain("<stream:stream from='a.b'>"), Some("a.b"));
        assert_eq!(server_domain("<stream:stream id='x'>"), None);
    }

    #[test]
    fn a_connection_the_server_ends_early_is_reopened_ever_more_slowly() {
        let start = std::time::Instant::now();
        let mut pace = Pace::default();
        let s = std::time::Duration::from_secs;
        assert_eq!(pace.wait(start), s(0));
        // Closed at once, again and again: 2, 4, 8 … seconds, never more
        // than two minutes.
        let mut now = start;
        let mut waits = Vec::new();
        for _ in 0..9 {
            let wait = pace.wait(now);
            now += wait;
            waits.push(wait.as_secs());
        }
        assert_eq!(waits, [2, 4, 8, 16, 32, 64, 120, 120, 120]);
        // A connection that lasted reconnects at once, and starts over.
        now += PACE_STABLE;
        assert_eq!(pace.wait(now), s(0));
        assert_eq!(pace.wait(now), s(2));
    }

    #[test]
    fn pings_and_roster_pushes_are_acknowledged_and_the_rest_refused() {
        let ping = Iq::Get {
            from: None,
            to: None,
            id: "1".into(),
            payload: tokio_xmpp::parsers::ping::Ping.into(),
        };
        assert!(matches!(answer(ping), Some(Stanza::Iq(Iq::Result { .. }))));
        let unknown = Iq::Get {
            from: None,
            to: None,
            id: "2".into(),
            payload: tokio_xmpp::minidom::Element::builder("query", "urn:example").build(),
        };
        assert!(matches!(
            answer(unknown),
            Some(Stanza::Iq(Iq::Error { .. }))
        ));
    }

    #[test]
    fn a_chat_message_is_reported_with_its_sender_and_delay() {
        let mut message = XmppMessage::chat(None).with_body(Lang::new(), "oi".into());
        message.from = Some(Jid::new("ana@localhost/Spark").unwrap());
        message.id = Some(Id("abc".into()));
        let heard = std::cell::RefCell::new(Vec::new());
        assert!(
            received(
                message.into(),
                &|incoming| heard.borrow_mut().push(incoming),
                "me"
            )
            .is_none()
        );
        match heard.into_inner().as_slice() {
            [Incoming::Message { chat, id, body, .. }] => {
                assert_eq!(
                    (chat.as_str(), id.as_str(), body.as_str()),
                    ("ana@localhost", "abc", "oi")
                );
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn attention_and_legacy_spark_buzz_report_attention() {
        for (kind, ns, tag) in [
            (MessageType::Headline, NS_ATTENTION, "attention"),
            (MessageType::Normal, NS_SPARK_BUZZ, "buzz"),
        ] {
            let mut message = XmppMessage::new_with_type(kind, None);
            message.from = Some(Jid::new("ana@localhost/Spark").unwrap());
            message.payloads.push(Element::builder(tag, ns).build());
            let heard = std::cell::RefCell::new(Vec::new());
            assert!(
                received(
                    message.into(),
                    &|incoming| heard.borrow_mut().push(incoming),
                    "me"
                )
                .is_none()
            );
            assert!(matches!(
                heard.into_inner().as_slice(),
                [Incoming::Attention { chat }] if chat == "ana@localhost"
            ));
        }
    }

    #[test]
    fn a_reply_strips_its_fallback_and_names_the_quoted_message() {
        let fallback = "> Ana: Reunião às 15h\n";
        let mut message =
            XmppMessage::chat(None).with_body(Lang::new(), format!("{fallback}Combinado!"));
        message.from = Some(Jid::new("ana@localhost/Spark").unwrap());
        message.id = Some(Id("r1".into()));
        message.payloads.extend(reply_elements(
            "m1",
            "ana@localhost",
            fallback.chars().count(),
        ));
        let heard = std::cell::RefCell::new(Vec::new());
        received(
            message.into(),
            &|incoming| heard.borrow_mut().push(incoming),
            "me",
        );
        match heard.into_inner().as_slice() {
            [
                Incoming::Message {
                    body,
                    reply: Some(reply),
                    ..
                },
            ] => {
                assert_eq!(body, "Combinado!");
                assert_eq!(reply.id, "m1");
                assert_eq!(reply.to.as_deref(), Some("ana@localhost"));
                assert_eq!(reply.fallback.as_deref(), Some("Ana: Reunião às 15h"));
            }
            other => panic!("unexpected {other:?}"),
        }
    }
}
