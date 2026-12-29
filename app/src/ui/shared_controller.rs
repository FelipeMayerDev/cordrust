use std::path::PathBuf;
use std::time::{Duration, Instant};

use dc_livekit::{ControlEvent, ControlSession, Participant};
use dc_shared_controller::{
    CallBinding, GuestMessage, HostGrant, Outcome, Peer,
    devices::{PhysicalGamepad, SystemGamepad},
    pairing::{Pending, Transcript},
    protocol::Message,
};
use gpui::{AnyElement, Context, div, prelude::*, px};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use super::{Root, color};

#[derive(Default)]
pub(super) struct State {
    session: Option<Session>,
    joining: Option<(Uuid, u64)>,
    status: Option<(String, Instant)>,
    retry_after: Option<(u64, Instant)>,
}

struct Session {
    id: Uuid,
    host: u64,
    me: u64,
    generation: u64,
    call_generation: u64,
    local_voice: String,
    channel: u64,
    route: Route,
    identity: Option<String>,
    transport: ControlSession,
    participants: Vec<Participant>,
    offer: Option<Offer>,
    request: Option<(u64, String, Instant)>,
    requested_host: Option<(String, Instant)>,
    pairing: Option<Pairing>,
    grant: Option<HostGrant<SystemGamepad>>,
    invitation: Option<Uuid>,
    capture: Option<PhysicalGamepad>,
    active: bool,
    sequence: u64,
}

/// What carries a session's messages. `room` is the same on both sides, and part of the code they compare.
#[derive(Clone, PartialEq)]
enum Route {
    /// The LiveKit room of a FockyTV live.
    FockyTv { server: String, room: String },
    /// The connection of a P2P share itself.
    P2p { room: String },
}

impl Route {
    fn room(&self) -> &str {
        let (Self::FockyTv { room, .. } | Self::P2p { room }) = self;
        room
    }
}

struct Offer {
    account: u64,
    target: String,
    binding: CallBinding,
    nonce: Uuid,
    expires: Instant,
}

struct Pairing {
    account: u64,
    transcript: Transcript,
    pending: Option<Pending>,
    local_confirmed: bool,
    remote_confirmed: bool,
    expires: Instant,
}

impl Session {
    fn hosting(&self) -> bool {
        self.host == self.me
    }

    fn send(&self, to: &str, message: Message) -> bool {
        serde_json::to_vec(&message)
            .is_ok_and(|bytes| self.transport.send(vec![to.to_owned()], bytes).is_ok())
    }

    fn remote<'a>(&self, pair: &'a Pairing) -> &'a str {
        if self.hosting() {
            &pair.transcript.guest_identity
        } else {
            &pair.transcript.host_identity
        }
    }

    fn send_guest(&self, message: GuestMessage) -> bool {
        self.pairing
            .as_ref()
            .is_some_and(|pair| self.send(self.remote(pair), Message::Guest { message }))
    }

    fn end(&self) {
        if let Some(pair) = &self.pairing {
            self.send(
                self.remote(pair),
                Message::End {
                    host_nonce: pair.transcript.host_nonce,
                    guest_nonce: pair.transcript.guest_nonce,
                },
            );
        }
    }
}

impl Root {
    fn controller_voice(&self, account: u64) -> Option<String> {
        let call = self.call.as_ref()?;
        self.stores
            .voice_members(call.guild, call.channel)
            .into_iter()
            .find(|state| state.user_id == account)
            .map(|state| state.session_id.clone())
    }

    fn controller_server(&self) -> Option<String> {
        self.fockytv_takes_go_live().then(|| {
            crate::plugins::with(|settings| {
                dc_fockytv::server(
                    settings
                        .value("FockyTV", "updateBranch")
                        .as_str()
                        .unwrap_or(dc_fockytv::INSIDER),
                )
                .to_owned()
            })
        })
    }

    /// How `host`'s stream is reached: as the stream itself goes, P2P before FockyTV.
    fn controller_route(&self, host: u64, me: u64) -> Option<Route> {
        let p2p = if host != me {
            self.p2p_screen(host)
        } else if self.p2p_takes_shares() {
            Some(self.p2p_open_hub()?.own_live()?)
        } else {
            None
        };
        if let Some(live) = p2p {
            let room = format!("p2p-{}-{}", self.call.as_ref()?.channel, live.id);
            return Some(Route::P2p { room });
        }
        let room = if host == me {
            dc_fockytv::stream_key(&self.stores.current_user.as_ref()?.username).ok()?
        } else {
            self.fockytv_live(host)?.key
        };
        Some(Route::FockyTv { server: self.controller_server()?, room })
    }

    fn controller_binding(
        &self,
        session: &Session,
        guest: u64,
        publication: Uuid,
    ) -> Option<CallBinding> {
        Some(CallBinding {
            channel: session.channel,
            host_voice_session: voice_binding(&self.controller_voice(session.host)?, publication),
            guest_voice_session: voice_binding(&self.controller_voice(guest)?, publication),
            publication,
        })
    }

    fn controller_join(&mut self, host: u64, cx: &mut Context<Self>) {
        if self.shared_controller.joining.is_some() || self.shared_controller.session.is_some() {
            return;
        }
        let Some((me, generation, call_generation, local_voice, channel, route)) = (|| {
            let me = self.stores.current_user.as_ref()?.id;
            let call = self.call.as_ref()?;
            let generation = self
                .controller_streams()
                .find(|(owner, _)| *owner == host)?
                .1;
            Some((
                me,
                generation,
                call.generation,
                self.controller_voice(me)?,
                call.channel,
                self.controller_route(host, me)?,
            ))
        })(
        ) else {
            return;
        };
        let id = Uuid::new_v4();
        let (reply, receiver) = tokio::sync::oneshot::channel();
        let request = match &route {
            Route::FockyTv { server, room } => crate::net::Request::PluginFockyTvController {
                room: room.clone(),
                server: server.clone(),
                name: if host == me {
                    format!("host-{me}")
                } else {
                    me.to_string()
                },
                reply,
            },
            Route::P2p { .. } => {
                let Some(hub) = self.p2p_open_hub().cloned() else {
                    return;
                };
                crate::net::Request::PluginP2pShare(crate::net::p2p_share::Command::Controller { hub, host, reply })
            }
        };
        if self.requests.send(request).is_err() {
            return;
        }
        self.shared_controller.joining = Some((id, host));
        self.shared_controller.status = None;
        self.shared_controller.retry_after = None;
        let p2p = matches!(route, Route::P2p { .. });
        tracing::info!(host, hosting = (host == me), room = %route.room(), p2p, "shared controller: joining");
        cx.notify();
        cx.spawn(async move |root, cx| {
            let Ok((transport, mut events)) = receiver.await else {
                let _ = root.update(cx, |root, cx| {
                    if root.shared_controller.joining == Some((id, host)) {
                        root.controller_stop("Conexão indisponível.", cx);
                    }
                });
                return;
            };
            let _ = root.update(cx, |root, cx| {
                if root.shared_controller.joining != Some((id, host)) {
                    return;
                }
                root.shared_controller.joining = None;
                root.shared_controller.session = Some(Session {
                    id,
                    host,
                    me,
                    generation,
                    call_generation,
                    local_voice,
                    channel,
                    route,
                    identity: None,
                    transport,
                    participants: Vec::new(),
                    offer: None,
                    request: None,
                    requested_host: None,
                    pairing: None,
                    grant: None,
                    invitation: None,
                    capture: None,
                    active: false,
                    sequence: 0,
                });
                cx.notify();
            });
            loop {
                cx.background_executor()
                    .timer(Duration::from_millis(33))
                    .await;
                if !root
                    .update(cx, |root, cx| root.controller_tick(id, &mut events, cx))
                    .unwrap_or(false)
                {
                    break;
                }
            }
        })
        .detach();
    }

    fn controller_clear(&mut self, cx: &mut Context<Self>) {
        self.shared_controller.joining = None;
        if let Some(session) = self.shared_controller.session.take() {
            session.end();
        }
        cx.notify();
    }

    fn controller_stop(&mut self, status: &str, cx: &mut Context<Self>) {
        let ended_host = self
            .shared_controller
            .session
            .as_ref()
            .filter(|s| !s.hosting())
            .map(|s| s.host)
            .or_else(|| self.shared_controller.joining.map(|(_, host)| host));
        self.shared_controller.joining = None;
        if let Some(session) = self.shared_controller.session.take() {
            tracing::info!(host = session.host, hosting = session.hosting(), status, "shared controller: stopped");
            session.end();
        }
        if let Some(host) = ended_host {
            self.shared_controller.retry_after = Some((host, Instant::now() + Duration::from_secs(5)));
        }
        let now = Instant::now();
        self.shared_controller.status = Some((status.into(), now));
        cx.notify();
        cx.spawn(async move |root, cx| {
            cx.background_executor().timer(Duration::from_secs(5)).await;
            let _ = root.update(cx, |root, cx| {
                if root
                    .shared_controller
                    .status
                    .as_ref()
                    .is_some_and(|(_, at)| *at == now)
                {
                    root.shared_controller.status = None;
                    cx.notify();
                }
            });
        })
        .detach();
    }

    fn controller_tick(
        &mut self,
        id: Uuid,
        events: &mut tokio::sync::mpsc::UnboundedReceiver<ControlEvent>,
        cx: &mut Context<Self>,
    ) -> bool {
        if self
            .shared_controller
            .session
            .as_ref()
            .is_none_or(|session| session.id != id)
        {
            return false;
        }
        let mut session = self.shared_controller.session.take().unwrap();
        let result = self.controller_poll(&mut session, events, cx);
        let auto_accept =
            !session.hosting() && session.invitation.is_some() && session.capture.is_none();
        self.shared_controller.session = Some(session);
        if let Err(status) = result {
            self.controller_stop(&status, cx);
            return false;
        }
        if auto_accept {
            self.controller_accept(cx);
        }
        true
    }

    fn controller_poll(
        &self,
        session: &mut Session,
        events: &mut tokio::sync::mpsc::UnboundedReceiver<ControlEvent>,
        cx: &mut Context<Self>,
    ) -> Result<(), String> {
        let now = Instant::now();
        let ended = || "Sessão de controle encerrada.".to_owned();
        if self.call.as_ref().is_none_or(|call| {
            !call.connected
                || call.channel != session.channel
                || call.generation != session.call_generation
        }) || self.stores.current_user.as_ref().map(|user| user.id) != Some(session.me)
            || self.controller_voice(session.me).as_ref() != Some(&session.local_voice)
            || self.controller_route(session.host, session.me).as_ref() != Some(&session.route)
            || !self
                .controller_streams()
                .any(|stream| stream == (session.host, session.generation))
        {
            return Err(ended());
        }
        if session
            .offer
            .as_ref()
            .is_some_and(|offer| now >= offer.expires)
        {
            return Err("O convite de controle expirou.".into());
        }
        if let Some(pair) = &session.pairing {
            let guest = if session.hosting() {
                pair.account
            } else {
                session.me
            };
            if self
                .controller_binding(session, guest, pair.transcript.binding.publication)
                .as_ref()
                != Some(&pair.transcript.binding)
                || ((pair.pending.is_some() || (!session.hosting() && !session.active))
                    && now >= pair.expires)
            {
                return Err(ended());
            }
        }
        for _ in 0..64 {
            match events.try_recv() {
                Ok(ControlEvent::Connected { identity }) => {
                    tracing::info!(
                        host = session.host,
                        hosting = session.hosting(),
                        identity = %identity,
                        participants = session.participants.len(),
                        "shared controller: connected"
                    );
                    session.identity = Some(identity);
                }
                Ok(ControlEvent::Participants(participants)) => {
                    tracing::debug!(
                        host = session.host,
                        hosting = session.hosting(),
                        count = participants.len(),
                        ?participants,
                        "shared controller: participants updated"
                    );
                    if session.pairing.as_ref().is_some_and(|pair| {
                        !participants
                            .iter()
                            .any(|peer| peer.identity == session.remote(pair))
                    }) {
                        return Err(ended());
                    }
                    session.participants = participants;
                }
                Ok(ControlEvent::Message { from, payload }) => {
                    if let Ok(message) = serde_json::from_slice(&payload) {
                        self.controller_message(session, &from, message, now)?;
                    }
                }
                Ok(ControlEvent::Ended(result)) => {
                    return Err(result.err().map_or_else(ended, |error| {
                        format!("Conexão de controle encerrada: {error:?}")
                    }));
                }
                Err(tokio::sync::mpsc::error::TryRecvError::Empty) => break,
                Err(tokio::sync::mpsc::error::TryRecvError::Disconnected) => return Err(ended()),
            }
            cx.notify();
        }
        // After the messages: those that waited while this window was busy are not the guest's silence.
        if let Some(grant) = &mut session.grant {
            grant.check(
                now,
                session
                    .pairing
                    .as_ref()
                    .map(|pair| &pair.transcript.binding),
            );
            if grant.ended() {
                return Err(ended());
            }
        }
        if session
            .request
            .as_ref()
            .is_some_and(|(_, _, deadline)| now >= *deadline)
        {
            session.request = None;
            cx.notify();
        }
        if session.pairing.is_none()
            && session
                .requested_host
                .as_ref()
                .is_some_and(|(target, deadline)| {
                    now >= *deadline
                        || !session
                            .participants
                            .iter()
                            .any(|peer| peer.identity == *target)
                })
        {
            session.requested_host = None;
            cx.notify();
        }
        if session.active
            && let Some(capture) = &mut session.capture
        {
            let gamepad = capture
                .state()
                .ok_or_else(|| "Controle físico desconectado.".to_owned())?;
            session.sequence += 1;
            // One that finds no room is made up for by the next, which is whole; a session that is over says so itself.
            session.send_guest(GuestMessage::State {
                invite: session.invitation.unwrap(),
                sequence: session.sequence,
                gamepad,
            });
        }
        Ok(())
    }

    fn controller_message(
        &self,
        session: &mut Session,
        from: &str,
        message: Message,
        now: Instant,
    ) -> Result<(), String> {
        if !is_controller(from) {
            return Ok(());
        }
        let Some(identity) = session.identity.clone() else {
            return Ok(());
        };
        let fail = || "Sessão de controle encerrada.".to_owned();
        match message {
            Message::Request { account }
                if session.hosting()
                    && account != session.me
                    && session.offer.is_none()
                    && session.pairing.is_none()
                    && session.request.is_none()
                    && self.controller_voice(account).is_some()
                    && session
                        .participants
                        .iter()
                        .any(|peer| peer.identity == from && peer.name == account.to_string()) =>
            {
                session.request = Some((account, from.to_owned(), now + Duration::from_secs(30)));
            }
            Message::Offer {
                host_account,
                guest_account,
                binding,
                host_nonce,
            } if !session.hosting()
                && session
                    .requested_host
                    .as_ref()
                    .is_some_and(|(target, deadline)| target == from && now < *deadline)
                && session.pairing.is_none()
                && host_account == session.host
                && guest_account == session.me
                && self
                    .controller_binding(session, session.me, binding.publication)
                    .as_ref()
                    == Some(&binding) =>
            {
                let transcript = Transcript {
                    room: session.route.room().to_owned(),
                    host_identity: from.to_owned(),
                    guest_identity: identity.clone(),
                    host_nonce,
                    guest_nonce: Uuid::new_v4(),
                    binding,
                };
                if let Some(pairing) = Pairing::new(host_account, transcript, &identity, now) {
                    if !session.send(
                        from,
                        Message::Answer {
                            host_nonce,
                            guest_nonce: pairing.transcript.guest_nonce,
                        },
                    ) {
                        return Err(fail());
                    }
                    session.pairing = Some(pairing);
                }
            }
            Message::Answer {
                host_nonce,
                guest_nonce,
            } if session.hosting() && session.pairing.is_none() => {
                if let Some(offer) = &session.offer
                    && offer.target == from
                    && offer.nonce == host_nonce
                    && self
                        .controller_binding(session, offer.account, offer.binding.publication)
                        .as_ref()
                        == Some(&offer.binding)
                {
                    let transcript = Transcript {
                        room: session.route.room().to_owned(),
                        host_identity: identity.clone(),
                        guest_identity: from.to_owned(),
                        host_nonce,
                        guest_nonce,
                        binding: offer.binding.clone(),
                    };
                    session.pairing = Pairing::new(offer.account, transcript, &identity, now);
                    session.offer = None;
                }
            }
            message => {
                let Some(pair) = session.pairing.as_mut() else {
                    return Ok(());
                };
                let hosting = session.host == session.me;
                let remote = if hosting {
                    &pair.transcript.guest_identity
                } else {
                    &pair.transcript.host_identity
                };
                if from != remote {
                    return Ok(());
                }
                let matches = |host, guest| {
                    host == pair.transcript.host_nonce && guest == pair.transcript.guest_nonce
                };
                match message {
                    Message::Confirm {
                        host_nonce,
                        guest_nonce,
                    } if matches(host_nonce, guest_nonce) => {
                        if let Some(pending) = &mut pair.pending {
                            pair.remote_confirmed =
                                pending.confirm_remote(from, &pair.transcript, now);
                        }
                    }
                    Message::Invite {
                        host_nonce,
                        guest_nonce,
                        invite,
                    } if !hosting
                        && matches(host_nonce, guest_nonce)
                        && !invite.is_nil()
                        && pair.local_confirmed
                        && pair.remote_confirmed
                        && session.invitation.is_none() =>
                    {
                        if pair
                            .pending
                            .take()
                            .and_then(|p| p.finish(&pair.transcript, now))
                            .is_some()
                        {
                            session.invitation = Some(invite);
                            pair.expires = now + Duration::from_secs(20);
                        }
                    }
                    Message::Active {
                        host_nonce,
                        guest_nonce,
                        invite,
                    } if !hosting
                        && matches(host_nonce, guest_nonce)
                        && session.invitation == Some(invite)
                        && session.capture.is_some() =>
                    {
                        session.active = true;
                    }
                    Message::Guest { message } if hosting => {
                        if let Some(grant) = &mut session.grant
                            && let Some(connection) = from
                                .strip_prefix("controller-")
                                .and_then(|id| Uuid::parse_str(id).ok())
                        {
                            let outcome = grant
                                .receive(
                                    now,
                                    Some(&pair.transcript.binding),
                                    Peer {
                                        account: pair.account,
                                        connection,
                                    },
                                    message,
                                    open_output,
                                )
                                .map_err(|error| {
                                    format!("Controle virtual indisponível: {error}")
                                })?;
                            if outcome == Outcome::Ended {
                                return Err(fail());
                            }
                            if outcome == Outcome::Accepted {
                                let invite = grant.invitation();
                                let ready = Message::Active {
                                    host_nonce: pair.transcript.host_nonce,
                                    guest_nonce: pair.transcript.guest_nonce,
                                    invite,
                                };
                                let target = remote.clone();
                                if !session.send(&target, ready) {
                                    return Err(fail());
                                }
                                session.active = true;
                            }
                        }
                    }
                    Message::End {
                        host_nonce,
                        guest_nonce,
                    } if matches(host_nonce, guest_nonce) => return Err(fail()),
                    _ => {}
                }
            }
        }
        Ok(())
    }

    fn controller_offer(&mut self, account: u64, target: String, cx: &mut Context<Self>) {
        let Some(mut state) = self.shared_controller.session.take() else {
            return;
        };
        if state.hosting()
            && state.offer.is_none()
            && state.pairing.is_none()
            && state
                .request
                .as_ref()
                .is_some_and(|(requester, identity, deadline)| {
                    *requester == account && *identity == target && Instant::now() < *deadline
                })
            && state
                .participants
                .iter()
                .any(|peer| peer.identity == target)
            && let Some(binding) = self.controller_binding(&state, account, Uuid::new_v4())
        {
            let host_nonce = Uuid::new_v4();
            if state.send(
                &target,
                Message::Offer {
                    host_account: state.me,
                    guest_account: account,
                    binding: binding.clone(),
                    host_nonce,
                },
            ) {
                state.offer = Some(Offer {
                    account,
                    target,
                    binding,
                    nonce: host_nonce,
                    expires: Instant::now() + Duration::from_secs(60),
                });
            }
        }
        state.request = None;
        self.shared_controller.session = Some(state);
        cx.notify();
    }

    fn controller_confirm(&mut self, cx: &mut Context<Self>) {
        let Some(session) = self.shared_controller.session.as_mut() else {
            return;
        };
        let Some(pair) = session.pairing.as_mut() else {
            return;
        };
        if let Some(pending) = &mut pair.pending {
            pair.local_confirmed = pending.confirm_local(&pair.transcript, Instant::now());
        }
        if let Some(pair) = session.pairing.as_ref().filter(|pair| pair.local_confirmed) {
            session.send(
                session.remote(pair),
                Message::Confirm {
                    host_nonce: pair.transcript.host_nonce,
                    guest_nonce: pair.transcript.guest_nonce,
                },
            );
        }
        cx.notify();
    }

    fn controller_grant(&mut self, cx: &mut Context<Self>) {
        let Some(mut session) = self.shared_controller.session.take() else {
            return;
        };
        let now = Instant::now();
        if session.hosting()
            && let Some(pair) = session.pairing.as_ref()
            && pair.local_confirmed
            && pair.remote_confirmed
            && let Some(binding) =
                self.controller_binding(&session, pair.account, pair.transcript.binding.publication)
            && binding == pair.transcript.binding
        {
            let pair = session.pairing.as_mut().unwrap();
            if let Some(verified) = pair
                .pending
                .take()
                .and_then(|pending| pending.finish(&pair.transcript, now))
                && let Some(grant) =
                    HostGrant::offer_verified(verified, pair.account, &binding, now)
            {
                let pair = session.pairing.as_ref().unwrap();
                if session.send(
                    session.remote(pair),
                    Message::Invite {
                        host_nonce: pair.transcript.host_nonce,
                        guest_nonce: pair.transcript.guest_nonce,
                        invite: grant.invitation(),
                    },
                ) {
                    session.grant = Some(grant);
                }
            }
        }
        self.shared_controller.session = Some(session);
        cx.notify();
    }

    fn controller_accept(&mut self, cx: &mut Context<Self>) {
        let Some(session) = self.shared_controller.session.as_mut() else {
            return;
        };
        let Some(invite) = session.invitation else {
            return;
        };
        if session.hosting()
            || session.capture.is_some()
            || session
                .pairing
                .as_ref()
                .is_none_or(|pair| Instant::now() >= pair.expires)
        {
            return;
        }
        match open_capture() {
            Ok(capture) if session.send_guest(GuestMessage::Accept { invite }) => {
                session.capture = Some(capture);
                cx.notify();
            }
            Ok(_) => self.controller_stop("Conexão de controle encerrada.", cx),
            Err(error) => {
                self.controller_stop(&format!("Controle físico indisponível: {error}"), cx)
            }
        }
    }

    pub(super) fn controller_watch_started(&mut self, owner: u64, cx: &mut Context<Self>) {
        if self
            .stores
            .current_user
            .as_ref()
            .is_some_and(|me| me.id != owner)
        {
            if self.shared_controller.joining.is_none() && self.shared_controller.session.is_none() {
                self.controller_join(owner, cx);
            } else {
                self.controller_sync(cx);
            }
        }
    }

    /// Keeps a viewer's controller session aligned with the watched FockyTV stream (preferring the focused stream
    /// tile when watching multiple streams, and rejoining after a transient disconnect or after another stream ends).
    pub(super) fn controller_sync(&mut self, cx: &mut Context<Self>) {
        let Some(me) = self.stores.current_user.as_ref().map(|me| me.id) else {
            return;
        };
        // Never interrupt our own hosted controller session or an in-progress pairing/request/grant.
        if let Some(session) = &self.shared_controller.session
            && (session.hosting()
                || session.active
                || session.pairing.is_some()
                || session.requested_host.is_some()
                || session.offer.is_some()
                || session.request.is_some())
        {
            return;
        }
        if let Some((_, joining_host)) = self.shared_controller.joining
            && joining_host == me
        {
            return;
        }
        let focused = match self.vv.focus.tile {
            Some((owner, super::video_tiles::TileKind::Stream)) if owner != me => Some(owner),
            _ => None,
        };
        let desired = focused
            .filter(|owner| self.controller_streams().any(|(stream_owner, _)| stream_owner == *owner))
            .or_else(|| {
                self.controller_streams()
                    .find(|(stream_owner, _)| *stream_owner != me)
                    .map(|(stream_owner, _)| stream_owner)
            });
        let Some(target_host) = desired else {
            return;
        };
        if let Some(session) = &self.shared_controller.session {
            if session.host == target_host {
                return;
            }
            // Switched focus to another watched FockyTV stream while idle: silently move to its room.
            self.controller_clear(cx);
        } else if let Some((_, joining_host)) = self.shared_controller.joining {
            if joining_host == target_host {
                return;
            }
            self.controller_clear(cx);
        }
        if let Some((failed_host, until)) = self.shared_controller.retry_after
            && failed_host == target_host
            && Instant::now() < until
        {
            return;
        }
        self.controller_join(target_host, cx);
    }

    pub(super) fn controller_host_button(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let me = self.stores.current_user.as_ref()?.id;
        self.controller_route(me, me)?;
        self.controller_streams().find(|(owner, _)| *owner == me)?;
        let enabled = self
            .shared_controller
            .session
            .as_ref()
            .is_some_and(Session::hosting)
            || self
                .shared_controller
                .joining
                .is_some_and(|(_, host)| host == me);
        Some(
            self.with_tip(
                "controller-host-tip",
                super::tooltip::Tip::text(
                    if enabled {
                        "Desativar controle compartilhado"
                    } else {
                        "Ativar controle compartilhado"
                    },
                    super::tooltip::Side::Top,
                ),
                div()
                    .id("controller-host")
                    .size(px(40.))
                    .rounded(px(8.))
                    .cursor_pointer()
                    .flex()
                    .items_center()
                    .justify_center()
                    .hover(|style| style.bg(gpui::hsla(0., 0., 1., 0.1)))
                    .child(super::icon(
                        "system_game_controller",
                        20.,
                        if enabled { "--green-300" } else { "--white" },
                    ))
                    .on_click(cx.listener(move |root, _, _, cx| {
                        root.controller_stop("Controle compartilhado desativado.", cx);
                        if !enabled {
                            root.controller_join(me, cx);
                        }
                    })),
                cx,
            )
            .into_any_element(),
        )
    }

    pub(super) fn controller_request_button(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let session = self
            .shared_controller
            .session
            .as_ref()
            .filter(|session| !session.hosting())?;
        session.identity.as_ref()?;
        let name = format!("host-{}", session.host);
        let mut hosts = session
            .participants
            .iter()
            .filter(|peer| is_controller(&peer.identity) && peer.name == name);
        let (Some(host), None) = (hosts.next(), hosts.next()) else {
            return None;
        };
        let target = host.identity.clone();
        let active_or_pending =
            session.requested_host.is_some() || session.pairing.is_some() || session.active;
        let tip = if session.active {
            "Encerrar controle compartilhado"
        } else if active_or_pending {
            "Cancelar controle compartilhado"
        } else {
            "Solicitar controle ao anfitrião"
        };
        let watched = session.host;
        Some(
            self.with_tip(
                "controller-request-tip",
                super::tooltip::Tip::text(tip, super::tooltip::Side::Top),
                div()
                    .id("controller-request")
                    .size(px(40.))
                    .rounded(px(8.))
                    .cursor_pointer()
                    .flex()
                    .items_center()
                    .justify_center()
                    .hover(|style| style.bg(gpui::hsla(0., 0., 1., 0.1)))
                    .child(super::icon(
                        "system_game_controller",
                        20.,
                        if active_or_pending {
                            "--green-300"
                        } else {
                            "--white"
                        },
                    ))
                    .on_click(cx.listener(move |root, _, _, cx| {
                        if active_or_pending {
                            root.controller_stop("Solicitação encerrada.", cx);
                            root.controller_join(watched, cx);
                        } else if let Some(session) = root.shared_controller.session.as_mut()
                            && session.host == watched
                            && session.requested_host.is_none()
                            && session.send(
                                &target,
                                Message::Request {
                                    account: session.me,
                                },
                            )
                        {
                            session.requested_host =
                                Some((target.clone(), Instant::now() + Duration::from_secs(30)));
                            cx.notify();
                        }
                    })),
                cx,
            )
            .into_any_element(),
        )
    }

    pub(super) fn shared_controller_panel(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let button = |id, title: &'static str| {
            div()
                .id(id)
                .cursor_pointer()
                .rounded(px(4.))
                .px(px(8.))
                .py(px(4.))
                .bg(color("--background-mod-subtle"))
                .hover(|style| style.bg(color("--background-mod-strong")))
                .child(title)
        };
        let panel = div()
            .absolute()
            .right(px(12.))
            .bottom(px(68.))
            .max_w(px(320.))
            .p(px(12.))
            .rounded(px(8.))
            .bg(color("--background-base-low"))
            .text_color(color("--text-default"))
            .text_sm()
            .flex()
            .flex_col()
            .gap(px(8.));
        let Some(session) = self.shared_controller.session.as_ref() else {
            let (status, _) = self.shared_controller.status.as_ref()?;
            return Some(panel.child(status.clone()).into_any_element());
        };
        if let Some((account, target, _)) = &session.request {
            let account = *account;
            let target = target.clone();
            return Some(
                panel
                    .child(format!(
                        "{} solicitou o controle",
                        self.user_of(account).username
                    ))
                    .child(
                        div()
                            .flex()
                            .gap(px(8.))
                            .child(
                                button("controller-dismiss", "Recusar").on_click(cx.listener(
                                    |root, _, _, cx| {
                                        if let Some(session) = &mut root.shared_controller.session {
                                            session.request = None;
                                        }
                                        cx.notify();
                                    },
                                )),
                            )
                            .child(button("controller-review", "Aceitar").on_click(cx.listener(
                                move |root, _, _, cx| {
                                    root.controller_offer(account, target.clone(), cx);
                                },
                            ))),
                    )
                    .into_any_element(),
            );
        }
        let pair = session.pairing.as_ref()?;
        if session.active || pair.pending.is_none() {
            return None;
        }
        let mut panel = panel.child(format!(
            "Compare o código com {}: {}",
            self.user_of(pair.account).username,
            pair.transcript.code()?
        ));
        if !pair.local_confirmed {
            panel = panel.child(
                button("controller-confirm", "O código confere")
                    .on_click(cx.listener(|root, _, _, cx| root.controller_confirm(cx))),
            );
        } else if session.hosting() && pair.remote_confirmed {
            panel = panel
                .child("O controle virtual fica visível para outros aplicativos no computador.")
                .child(
                    button("controller-grant", "Autorizar controle")
                        .on_click(cx.listener(|root, _, _, cx| root.controller_grant(cx))),
                );
        } else {
            panel = panel.child("Aguardando o outro participante.");
        }
        Some(panel.into_any_element())
    }
}

impl Pairing {
    fn new(account: u64, transcript: Transcript, local: &str, now: Instant) -> Option<Self> {
        Some(Self {
            account,
            pending: Some(Pending::new(transcript.clone(), local, now)?),
            transcript,
            local_confirmed: false,
            remote_confirmed: false,
            expires: now + Duration::from_secs(60),
        })
    }
}
fn open_capture() -> std::io::Result<PhysicalGamepad> {
    let path = std::env::var_os("FOCKYTV_CONTROLLER_SDL2")
        .map(PathBuf::from)
        .or_else(|| packaged_runtime("SDL2.dll"))
        .or_else(linux_sdl2)
        .ok_or_else(|| std::io::Error::other("Configure the trusted SDL2 runtime path."))?;
    let index = std::env::var("FOCKYTV_CONTROLLER_GAMEPAD_INDEX")
        .ok()
        .and_then(|value| value.parse().ok());
    // Only a user-provided, trusted installed library can satisfy this configuration.
    unsafe { PhysicalGamepad::open(&path, index) }
}

#[cfg(target_os = "linux")]
fn open_output() -> std::io::Result<SystemGamepad> {
    SystemGamepad::open()
}

#[cfg(target_os = "windows")]
fn open_output() -> std::io::Result<SystemGamepad> {
    let path = std::env::var_os("FOCKYTV_CONTROLLER_VIGEM")
        .map(PathBuf::from)
        .or_else(|| packaged_runtime("ViGEmClient.dll"))
        .ok_or_else(|| std::io::Error::other("Configure the trusted ViGEmClient runtime path."))?;
    unsafe { SystemGamepad::open(&path) }
}

fn packaged_runtime(filename: &str) -> Option<PathBuf> {
    if !cfg!(target_os = "windows") {
        return None;
    }
    let executable = std::env::current_exe().ok()?;
    let path = executable
        .parent()?
        .join("app/assets/native/gamepad")
        .join(filename);
    path.is_file().then_some(path)
}

fn linux_sdl2() -> Option<PathBuf> {
    if !cfg!(target_os = "linux") {
        return None;
    }
    let architecture = std::env::consts::ARCH;
    [
        PathBuf::from("/usr/lib/libSDL2-2.0.so.0"),
        PathBuf::from("/usr/lib64/libSDL2-2.0.so.0"),
        PathBuf::from(format!(
            "/usr/lib/{architecture}-linux-gnu/libSDL2-2.0.so.0"
        )),
    ]
    .into_iter()
    .find(|path| path.is_file())
}

fn is_controller(identity: &str) -> bool {
    identity
        .strip_prefix("controller-")
        .and_then(|id| Uuid::parse_str(id).ok())
        .is_some_and(|id| !id.is_nil())
}

fn voice_binding(session: &str, publication: Uuid) -> String {
    let mut hash = Sha256::new();
    hash.update(b"fockytv-controller-voice-v1");
    hash.update(publication.as_bytes());
    hash.update(session.as_bytes());
    format!("{:x}", hash.finalize())
}
