//! Gamepad control over LiveKit's data channels: a controller joins a live room with a token that can publish and
//! receive data but never media, and exchanges messages with the other controllers in the room.
//!
//! The session is LiveKit's two-connection mode, as for media. The publisher connection carries the outgoing
//! messages on the `_reliable` data channel it offers; the subscriber connection takes the server's offer and
//! receives the messages addressed to this participant. The server stamps every forwarded message with its sender's
//! identity, so a receiver checks who sent it against the grant it gave.

use super::signal::{self, Refusal, Signal};
use super::{Failure, Keepalive, Peer, Stop, Stopped, accept, answer, stop_pair, until_stopped};
use livekit_protocol::{
    DataPacket, JoinResponse, ParticipantInfo, SignalTarget, UserPacket, data_packet,
    participant_info, signal_request, signal_response,
};
use prost::Message;
use std::collections::BTreeMap;
use std::time::{Duration, Instant};
use str0m::change::SdpPendingOffer;
use str0m::channel::{ChannelConfig, ChannelId, Reliability};
use str0m::{Event as RtcEvent, Input, Rtc};
use tokio::sync::{mpsc, watch};
use tracing::{debug, info};

/// The topic every control message carries. Messages on other topics are not for this module.
pub const TOPIC: &str = "fockytv-controller";
/// Largest payload accepted in either direction. A gamepad snapshot is a few dozen bytes.
pub const MAX_PAYLOAD: usize = 4096;
const RELIABLE: &str = "_reliable";
const LOSSY: &str = "_lossy";

#[derive(Clone)]
pub struct ControlConfig {
    pub client: reqwest::Client,
    pub base_url: String,
    pub room: String,
    /// The name the others see for this controller.
    pub viewer: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Participant {
    pub identity: String,
    pub name: String,
}

pub enum ControlEvent {
    /// Both connections are up. `identity` is this controller's own.
    Connected { identity: String },
    /// The room's other participants, from the server's updates.
    Participants(Vec<Participant>),
    /// A message from `from`, the identity the server stamped on it.
    Message { from: String, payload: Vec<u8> },
    /// The session is over: `Ok` when it was stopped, otherwise the reason it failed.
    Ended(Result<(), Failure>),
}

/// The owner's handle. Dropping it ends the session.
pub struct ControlSession {
    outgoing: mpsc::Sender<Outgoing>,
    _stop: Stop,
}

/// A message on its way out: to the identities in `to`, or to everyone when that is empty.
pub struct Outgoing {
    pub to: Vec<String>,
    pub payload: Vec<u8>,
}

impl ControlSession {
    /// A session with no room behind it: the caller delivers what comes out of the receiver, which closes when the
    /// session is dropped.
    pub fn carried() -> (Self, mpsc::Receiver<Outgoing>) {
        let (outgoing, messages) = mpsc::channel(64);
        (Self { outgoing, _stop: stop_pair().0 }, messages)
    }

    /// Sends `payload` to the identities in `to`, or to everyone in the room when `to` is empty.
    /// Fails once the session has ended or when the payload is too large.
    pub fn send(&self, to: Vec<String>, payload: Vec<u8>) -> Result<(), Failure> {
        if payload.len() > MAX_PAYLOAD {
            return Err(Failure::Session(
                "the control message is too large".to_owned(),
            ));
        }
        self.outgoing
            .try_send(Outgoing { to, payload })
            .map_err(|error| Failure::Session(format!("the control message could not be queued: {error}")))
    }
}

/// Joins the room in the background. The events end with [`ControlEvent::Ended`].
pub fn start(config: ControlConfig) -> (ControlSession, mpsc::UnboundedReceiver<ControlEvent>) {
    let (stop, stopped) = stop_pair();
    let (outgoing, outgoing_rx) = mpsc::channel(16);
    let (events_tx, events_rx) = mpsc::unbounded_channel();
    tokio::spawn(async move {
        let result = run(&config, outgoing_rx, &events_tx, stopped).await;
        let _ = events_tx.send(ControlEvent::Ended(result));
    });
    (
        ControlSession {
            outgoing,
            _stop: stop,
        },
        events_rx,
    )
}

async fn run(
    config: &ControlConfig,
    outgoing: mpsc::Receiver<Outgoing>,
    events: &mpsc::UnboundedSender<ControlEvent>,
    mut stopped: Stopped,
) -> Result<(), Failure> {
    let joined = tokio::select! {
        joined = join(config) => joined,
        _ = until_stopped(&mut stopped.stopped) => Ok(None),
    };
    let result = match joined {
        Ok(Some((mut signal, join))) => {
            let result = session(events, outgoing, &mut signal, &join, &mut stopped.stopped).await;
            signal.leave().await;
            result
        }
        Ok(None) => Ok(()),
        Err(failure) => Err(failure),
    };
    if let Err(failure) = &result {
        tracing::warn!(room = config.room, ?failure, "livekit: controller ended with error");
    } else {
        debug!(room = config.room, "livekit: controller ended");
    }
    let _ = stopped.finished.send_replace(true);
    result
}

async fn join(config: &ControlConfig) -> Result<Option<(Signal, JoinResponse)>, Failure> {
    let grant = match signal::grant_controller(
        &config.client,
        &config.base_url,
        &config.room,
        config.viewer.as_deref(),
    )
    .await
    {
        Ok(grant) => grant,
        Err(Refusal::Answered { status, reason }) => {
            return Err(Failure::Endpoint(format!("{status}: {reason}")));
        }
        Err(Refusal::Failed(failure)) => return Err(failure),
    };
    // The subscriber connection carries data channels. Subscribing to media would ask the server to add
    // tracks for which the data-only peer has no codecs and trigger a reconnect.
    let url = signal::signal_url(&config.base_url, &grant.path, &grant.token, false)
        .map_err(Failure::Endpoint)?;
    let (signal, join) = Signal::connect(url).await?;
    info!(
        room = config.room,
        server = join.server_version,
        "livekit: joined as a controller"
    );
    Ok(Some((signal, join)))
}

/// One controller's session, from the join to the goodbye.
async fn session(
    events: &mpsc::UnboundedSender<ControlEvent>,
    mut outgoing: mpsc::Receiver<Outgoing>,
    signal: &mut Signal,
    join: &JoinResponse,
    stopped: &mut watch::Receiver<bool>,
) -> Result<(), Failure> {
    let identity = join
        .participant
        .as_ref()
        .map(|participant| participant.identity.clone())
        .unwrap_or_default();
    let mut participants = BTreeMap::new();
    update_participants(&mut participants, &identity, &join.other_participants);
    let _ = events.send(ControlEvent::Participants(
        participants.values().cloned().collect(),
    ));
    let mut subscriber = Peer::open(subscriber_engine(), join).await?;
    let mut publisher = Peer::open(Rtc::builder().build(Instant::now()), join).await?;
    let mut keepalive = Keepalive::new(join);
    let mut sub_events = Vec::new();
    let mut pub_events = Vec::new();
    let mut sub_up = false;
    let mut sub_candidates_sent = false;
    let mut pub_up = false;
    let mut reliable: Option<ChannelId> = None;
    let mut told_connected = false;
    let mut connect_by: Option<Instant> = None;

    // The publisher connection offers the data channels, and the server answers.
    let (offer_sdp, pending) = offer_data(&mut publisher.rtc)?;
    let mut answer_pending = Some(pending);
    signal
        .send(signal_request::Message::Offer(signal::description(
            "offer", offer_sdp,
        )))
        .await?;
    for candidate in publisher.candidates.clone() {
        signal
            .send(signal::trickle(&candidate, SignalTarget::Publisher))
            .await?;
    }
    connect_by.get_or_insert(Instant::now() + dc_whip::CONNECT_TIMEOUT);
    publisher
        .input(Input::Timeout(Instant::now()), &mut pub_events)
        .await?;

    let result = loop {
        let connect_deadline =
            connect_by.unwrap_or_else(|| Instant::now() + Duration::from_secs(3_600));
        let wake = publisher
            .wake(pub_up, connect_deadline)
            .min(subscriber.wake(sub_up, connect_deadline));
        let step: Result<(), Failure> = tokio::select! {
            biased;
            _ = until_stopped(stopped) => break Ok(()),
            message = signal.recv() => match message {
                Ok(message) => {
                    keepalive.heard();
                    match message {
                        signal_response::Message::Offer(offer) => {
                            match answer(&mut subscriber.rtc, &offer.sdp) {
                                Ok(sdp) => {
                                    let first = !sub_candidates_sent;
                                    sub_candidates_sent = true;
                                    connect_by.get_or_insert(Instant::now() + dc_whip::CONNECT_TIMEOUT);
                                    let mut sent = signal
                                        .send(signal_request::Message::Answer(signal::description("answer", sdp)))
                                        .await;
                                    if first {
                                        for candidate in subscriber.candidates.clone() {
                                            sent = sent.and(
                                                signal.send(signal::trickle(&candidate, SignalTarget::Subscriber)).await,
                                            );
                                        }
                                    }
                                    sent
                                }
                                Err(failure) => Err(failure),
                            }
                        }
                        signal_response::Message::Answer(remote) => match answer_pending.take() {
                            Some(pending) => accept(&mut publisher.rtc, pending, &remote.sdp),
                            None => Ok(()),
                        },
                        signal_response::Message::Trickle(trickle) => {
                            if let Some(candidate) = signal::candidate(&trickle) {
                                if trickle.target() == SignalTarget::Subscriber {
                                    subscriber.rtc.add_remote_candidate(candidate);
                                } else {
                                    publisher.rtc.add_remote_candidate(candidate);
                                }
                            }
                            Ok(())
                        }
                        signal_response::Message::Update(update) => {
                            update_participants(&mut participants, &identity, &update.participants);
                            let _ = events.send(ControlEvent::Participants(participants.values().cloned().collect()));
                            Ok(())
                        }
                        signal_response::Message::Leave(leave) => break Err(signal::left(&leave)),
                        _ => Ok(()),
                    }
                    .and(subscriber.input(Input::Timeout(Instant::now()), &mut sub_events).await)
                    .and(publisher.input(Input::Timeout(Instant::now()), &mut pub_events).await)
                }
                Err(failure) => break Err(failure),
            },
            _ = subscriber.socket.readable() => subscriber.receive(&mut sub_events).await,
            _ = publisher.socket.readable() => publisher.receive(&mut pub_events).await,
            _ = tokio::time::sleep_until(wake.into()) => {
                if !(pub_up && sub_up) && connect_by.is_some_and(|by| Instant::now() >= by) {
                    break Err(Failure::ConnectTimeout);
                }
                let now = Instant::now();
                match subscriber.input(Input::Timeout(now), &mut sub_events).await {
                    Ok(()) => publisher.input(Input::Timeout(now), &mut pub_events).await,
                    Err(failure) => Err(failure),
                }
            },
            message = outgoing.recv() => match message {
                Some(message) => send(&mut publisher, reliable, message, &mut pub_events).await,
                None => break Ok(()),
            },
            _ = keepalive.tick() => keepalive.ping(signal).await,
        };
        if let Err(failure) = step {
            break Err(failure);
        }
        for event in pub_events.drain(..) {
            match event {
                RtcEvent::Connected => pub_up = true,
                RtcEvent::ChannelOpen(id, label) if label == RELIABLE => reliable = Some(id),
                _ => {}
            }
        }
        for event in sub_events.drain(..) {
            match event {
                RtcEvent::Connected => sub_up = true,
                RtcEvent::ChannelData(data) => {
                    if let Some((from, payload)) = decode(&data.data) {
                        let _ = events.send(ControlEvent::Message { from, payload });
                    }
                }
                _ => {}
            }
        }
        if pub_up && sub_up && reliable.is_some() && !told_connected {
            told_connected = true;
            info!(
                identity = %identity,
                participants = participants.len(),
                "livekit: controller connected"
            );
            let _ = events.send(ControlEvent::Connected {
                identity: identity.clone(),
            });
        }
    };
    subscriber.close().await;
    publisher.close().await;
    result
}

/// The subscriber connection takes the server's offer, which carries the data channels the server opens for the
/// controller. Only the data channel is used, so no media codec is enabled.
fn subscriber_engine() -> Rtc {
    Rtc::builder().clear_codecs().build(Instant::now())
}

/// The publisher's offer: the two data channels LiveKit clients open, `_reliable` (ordered, retransmitted) and
/// `_lossy` (unordered, never retransmitted).
fn offer_data(rtc: &mut Rtc) -> Result<(String, SdpPendingOffer), Failure> {
    let mut change = rtc.sdp_api();
    change.add_channel_with_config(ChannelConfig {
        label: RELIABLE.to_owned(),
        ordered: true,
        reliability: Reliability::Reliable,
        ..Default::default()
    });
    change.add_channel_with_config(ChannelConfig {
        label: LOSSY.to_owned(),
        ordered: false,
        reliability: Reliability::MaxRetransmits { retransmits: 0 },
        ..Default::default()
    });
    let (offer, pending) = change
        .apply()
        .ok_or_else(|| Failure::Session("the data offer could not be made".to_owned()))?;
    Ok((offer.to_sdp_string(), pending))
}

/// Writes one message on the reliable channel and flushes it. Before the channel opens, the message is dropped and
/// logged: a caller sends only after [`ControlEvent::Connected`].
async fn send(
    publisher: &mut Peer,
    reliable: Option<ChannelId>,
    message: Outgoing,
    events: &mut Vec<RtcEvent>,
) -> Result<(), Failure> {
    let Some(id) = reliable else {
        debug!("livekit: a control message was sent before the channel opened");
        return Ok(());
    };
    #[allow(deprecated)]
    let packet = DataPacket {
        kind: data_packet::Kind::Reliable as i32,
        destination_identities: message.to,
        value: Some(data_packet::Value::User(UserPacket {
            payload: message.payload,
            topic: Some(TOPIC.to_owned()),
            ..Default::default()
        })),
        ..Default::default()
    };
    let bytes = packet.encode_to_vec();
    let written = publisher
        .rtc
        .channel(id)
        .ok_or_else(|| Failure::Session("the control channel is gone".to_owned()))?
        .write(true, &bytes)
        .map_err(|error| Failure::Session(error.to_string()))?;
    if !written {
        return Err(Failure::Session("the control channel's buffer is full".to_owned()));
    }
    publisher.drain(events).await
}

/// The sender and payload of a message on the control topic; `None` for anything else.
fn decode(bytes: &[u8]) -> Option<(String, Vec<u8>)> {
    let packet = DataPacket::decode(bytes).ok()?;
    let data_packet::Value::User(user) = packet.value? else {
        return None;
    };
    if user.topic.as_deref() != Some(TOPIC) || user.payload.len() > MAX_PAYLOAD {
        return None;
    }
    Some((packet.participant_identity, user.payload))
}

fn participant(info: &ParticipantInfo) -> Participant {
    Participant {
        identity: info.identity.clone(),
        name: info.name.clone(),
    }
}

fn update_participants(
    people: &mut BTreeMap<String, Participant>,
    own: &str,
    updates: &[ParticipantInfo],
) {
    for p in updates {
        if p.identity == own || p.identity.is_empty() {
            continue;
        }
        if p.state() == participant_info::State::Disconnected {
            people.remove(&p.identity);
        } else {
            people.insert(p.identity.clone(), participant(p));
        }
    }
}

#[cfg(test)]
mod participant_tests {
    use super::*;

    #[test]
    fn incremental_updates_preserve_other_members_and_remove_departures() {
        let info = |id: &str, name: &str, state: participant_info::State| ParticipantInfo {
            identity: id.into(),
            name: name.into(),
            state: state as i32,
            ..Default::default()
        };
        let mut people = BTreeMap::new();
        update_participants(
            &mut people,
            "me",
            &[
                info("me", "Self", participant_info::State::Active),
                info("a", "Alice", participant_info::State::Active),
                info("b", "Bob", participant_info::State::Active),
            ],
        );
        update_participants(
            &mut people,
            "me",
            &[info("a", "Alicia", participant_info::State::Active)],
        );
        assert_eq!(people.len(), 2);
        assert_eq!(people["a"].name, "Alicia");
        update_participants(
            &mut people,
            "me",
            &[info("a", "", participant_info::State::Disconnected)],
        );
        assert_eq!(
            people.keys().map(String::as_str).collect::<Vec<_>>(),
            vec!["b"]
        );
    }
}
