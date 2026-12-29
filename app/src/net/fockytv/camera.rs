//! The camera publishes filtered video to its own LiveKit room and can serve direct viewers alongside it.

use super::{P2pRoom, ROOM_CONNECT, ROOM_PING, Update, Viewer, client, locked};
use crate::plugins::fockytv::Notice;
use dc_fockytv::jam::{self, Out};
use dc_livekit::{PublishConfig, VideoFrame};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::{mpsc, watch};
use tokio::task::JoinHandle;
use tracing::info;

pub(crate) struct CameraRequest {
    pub room: String,
    pub server: &'static str,
    pub owner: u64,
    pub local_user: u64,
    pub hub: dc_voice::VideoHub,
    pub generation: u64,
    pub stop: watch::Receiver<()>,
    pub mode: CameraMode,
}

pub(crate) enum CameraMode {
    Publish { device: String },
    Watch { viewer: String },
}

pub(crate) fn camera(request: CameraRequest, updates: mpsc::UnboundedSender<Update>) {
    tokio::spawn(async move {
        let generation = request.generation;
        let owner = request.owner;
        match &request.mode {
            CameraMode::Publish { device } => {
                if let Err(reason) = publish_camera(&request, device.clone(), &updates).await {
                    let _ = updates.send(Update::PluginFockyTvCamera {
                        generation,
                        result: Err(reason),
                    });
                }
            }
            CameraMode::Watch { viewer } => {
                watch_camera(&request, viewer.clone()).await;
                let _ = updates.send(Update::PluginFockyTvCameraEnded { owner, generation });
            }
        }
    });
}

async fn publish_camera(
    request: &CameraRequest,
    device: String,
    updates: &mpsc::UnboundedSender<Update>,
) -> Result<(), String> {
    use dc_media::camera::{self, Camera};
    // A quick off/on or device change must release the device and room before opening the next camera.
    static ACTIVE: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    let mut stop = request.stop.clone();
    let _active = tokio::select! {
        biased;
        _ = stop.changed() => return Ok(()),
        active = ACTIVE.lock() => active,
    };
    let (events, mut received) = mpsc::unbounded_channel();
    let publisher = dc_livekit::Publisher::start(
        tokio::runtime::Handle::current(),
        PublishConfig {
            base_url: request.server.to_owned(),
            room: request.room.clone(),
            width: camera::WIDTH as u32,
            height: camera::HEIGHT as u32,
            max_bitrate: camera::BITRATE,
            audio: false,
            video_source: dc_livekit::VideoSource::Camera,
            metadata: None,
            client: client(),
        },
        events,
    );
    let sink = Arc::downgrade(&publisher);
    let direct = Arc::<Mutex<Vec<Viewer>>>::default();
    let direct_sink = Arc::downgrade(&direct);
    let hub = request.hub.clone();
    let owner = request.owner;
    let cancelled = stop.clone();
    let capture = tokio::task::spawn_blocking(move || {
        Camera::start(
            (!device.is_empty()).then_some(device.as_str()),
            move |frame| {
                if cancelled.has_changed().is_err() {
                    return;
                }
                hub.camera_picture(owner, frame.preview);
                if let Some(frame) = frame.encoded {
                    if let Some(direct) = direct_sink.upgrade() {
                        for viewer in locked(&direct).iter() {
                            let _ = viewer.session.video(VideoFrame {
                                data: frame.data.clone(),
                                timestamp: frame.timestamp,
                                keyframe: frame.keyframe,
                            });
                        }
                    }
                    if let Some(publisher) = sink.upgrade()
                        && publisher.connected()
                    {
                        let _ = publisher.video(VideoFrame {
                            data: frame.data,
                            timestamp: frame.timestamp,
                            keyframe: frame.keyframe,
                        });
                    }
                }
            },
        )
        .map_err(|error| error.to_string())
    })
    .await
    .map_err(|error| format!("Camera worker: {error}"))?;
    let capture = match capture {
        Ok(capture) => capture,
        Err(reason) => {
            publisher.stop().await;
            return Err(reason);
        }
    };
    let (party_tx, mut party_rx) = mpsc::unbounded_channel();
    let (party_out, party_in) = mpsc::unbounded_channel();
    let (ended, mut direct_ended) = mpsc::unbounded_channel();
    let mut p2p = P2pRoom {
        viewers: Arc::downgrade(&direct),
        room: party_out,
        members: Vec::new(),
        on: crate::plugins::fockytv::p2p_on(),
        opened: 0,
        ended,
    };
    let mut party_in = Some(party_in);
    let mut party = None;
    let mut poll = tokio::time::interval(Duration::from_millis(60));
    let result = loop {
        tokio::select! {
            biased;
            _ = stop.changed() => break Ok(()),
            event = received.recv() => match event {
                Some(dc_livekit::Event::Connected) => {
                    capture.force_keyframe();
                    if let Some(outgoing) = party_in.take() {
                        party = Some(open_camera_party(request, outgoing, party_tx.clone()));
                    }
                    let _ = updates.send(Update::PluginFockyTvCamera { generation: request.generation, result: Ok(()) });
                }
                Some(dc_livekit::Event::Refused { status, reason }) => break Err(format!("FockyTV ({status}): {reason}")),
                Some(dc_livekit::Event::Failed(error)) => break Err(Notice::failed(&error).body),
                Some(dc_livekit::Event::Ended) | None => break Err("FockyTV camera disconnected".into()),
                _ => {}
            },
            Some(jam::Event::P2p(signal)) = party_rx.recv(), if party.is_some() => {
                p2p.signal(signal).await;
            }
            Some((nick, id, event)) = direct_ended.recv() => p2p.session_event(&nick, id, event),
            _ = poll.tick() => {
                if capture.finished() {
                    break Err(capture.error().unwrap_or_else(|| "The camera stopped".into()));
                }
                p2p.switched(crate::plugins::fockytv::p2p_on());
                let direct_keyframe = locked(&direct).iter().fold(false, |wanted, viewer| {
                    wanted | viewer.session.take_keyframe_request()
                });
                if publisher.take_keyframe_request() || direct_keyframe {
                    capture.force_keyframe();
                }
            }
        }
    };
    if let Some(party) = party {
        party.abort();
    }
    drop(direct);
    let close_camera = tokio::task::spawn_blocking(move || drop(capture));
    publisher.stop().await;
    let _ = close_camera.await;
    result
}

fn open_camera_party(
    request: &CameraRequest,
    outgoing: mpsc::UnboundedReceiver<Out>,
    events: mpsc::UnboundedSender<jam::Event>,
) -> JoinHandle<()> {
    let nick = request.local_user.to_string();
    tokio::spawn(jam::run(
        jam::camera_url(request.server, request.owner, &nick),
        nick,
        outgoing,
        events,
        ROOM_CONNECT,
        ROOM_PING,
    ))
}

async fn watch_camera(request: &CameraRequest, viewer: String) {
    use dc_livekit::SubEvent;
    let mut stop = request.stop.clone();
    let start_relay = || {
        let (send, receive) = mpsc::unbounded_channel();
        let session = dc_livekit::Subscriber::start(
            tokio::runtime::Handle::current(),
            dc_livekit::SubscribeConfig {
                base_url: request.server.to_owned(),
                room: request.room.clone(),
                viewer: Some(viewer.clone()),
                client: client(),
            },
            send,
        );
        (Some(session), receive)
    };
    let mut external = dc_voice::ExternalStream::camera(&request.hub, request.owner);
    let (mut relay, mut received) = start_relay();
    let (signals, mut party_events) = mpsc::unbounded_channel();
    let (party_out, outgoing) = mpsc::unbounded_channel();
    let party = open_camera_party(request, outgoing, signals);
    let owner = request.owner.to_string();
    let mut direct: Option<Arc<dc_livekit::SubHandle>> = None;
    let mut direct_events: Option<mpsc::UnboundedReceiver<SubEvent>> = None;
    let mut offer: Option<tokio::sync::oneshot::Receiver<String>> = None;
    let mut answer: Option<tokio::sync::oneshot::Sender<String>> = None;
    loop {
        tokio::select! {
            biased;
            _ = stop.changed() => break,
            Some(event) = party_events.recv() => match event {
                jam::Event::P2p(jam::P2p::Ready { from }) if from == owner && direct.is_none() => {
                    let (offer_send, offer_receive) = tokio::sync::oneshot::channel();
                    let (answer_send, answer_receive) = tokio::sync::oneshot::channel();
                    let (send, receive) = mpsc::unbounded_channel();
                    direct = Some(dc_livekit::Subscriber::direct(
                        tokio::runtime::Handle::current(), dc_livekit::DirectConfig::CAMERA, offer_send, answer_receive, send,
                    ));
                    direct_events = Some(receive);
                    offer = Some(offer_receive);
                    answer = Some(answer_send);
                }
                jam::Event::P2p(jam::P2p::Answer { from, sdp }) if from == owner => {
                    if let Some(answer) = answer.take() {
                        let _ = answer.send(sdp);
                    }
                }
                jam::Event::P2p(
                    jam::P2p::Unavailable { from } | jam::P2p::Bye { from } | jam::P2p::Left(from),
                ) if from == owner => {
                    if let Some(session) = direct.as_ref() {
                        session.stop().await;
                    }
                }
                _ => {}
            },
            sent = async { offer.as_mut().expect("offer branch requires a receiver").await }, if offer.is_some() => {
                offer = None;
                if let Ok(sdp) = sent {
                    let _ = party_out.send(Out::Line(jam::p2p_offer(&owner, &sdp)));
                }
            }
            event = async { direct_events.as_mut().expect("direct branch requires a receiver").recv().await }, if direct_events.is_some() => match event {
                Some(SubEvent::Video { codec, data, rtp_time, keyframe, .. }) => {
                    if keyframe && let Some(session) = relay.take() {
                        info!("fockytv camera: watching over P2P");
                        external = dc_voice::ExternalStream::camera(&request.hub, request.owner);
                        session.stop().await;
                    }
                    if let Some(session) = direct.as_ref() {
                        if relay.is_none() {
                            camera_picture(&external, session, codec, &data, rtp_time, keyframe);
                        } else {
                            session.request_keyframe();
                        }
                    }
                }
                Some(SubEvent::Failed(_) | SubEvent::Ended) | None => {
                    direct.take();
                    direct_events = None;
                    offer = None;
                    answer = None;
                    let _ = party_out.send(Out::Line(jam::p2p("p2p-bye", &owner)));
                    if relay.is_none() {
                        info!("fockytv camera: returning to LiveKit");
                        external = dc_voice::ExternalStream::camera(&request.hub, request.owner);
                        (relay, received) = start_relay();
                    }
                }
                _ => {}
            },
            event = received.recv(), if relay.is_some() => match event {
                Some(SubEvent::Video { codec, data, rtp_time, keyframe, .. }) => {
                    if let Some(session) = relay.as_ref() {
                        camera_picture(&external, session, codec, &data, rtp_time, keyframe);
                    }
                }
                Some(SubEvent::PublisherLeft | SubEvent::Failed(_) | SubEvent::Ended) | None => break,
                _ => {}
            }
        }
    }
    drop(external);
    party.abort();
    if let Some(session) = relay {
        session.stop().await;
    }
}

fn camera_picture(
    external: &dc_voice::ExternalStream,
    session: &dc_livekit::SubHandle,
    codec: dc_livekit::VideoCodec,
    data: &[u8],
    rtp_time: u64,
    keyframe: bool,
) {
    let codec = match codec {
        dc_livekit::VideoCodec::H264 => dc_media::decode::Codec::H264,
        dc_livekit::VideoCodec::Vp8 => dc_media::decode::Codec::Vp8,
    };
    if external.video(codec, data, rtp_time as u32, keyframe) {
        session.request_keyframe();
    }
}
