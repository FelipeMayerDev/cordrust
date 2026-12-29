//! The side channel of a call (`dc_voice::side_channel`) through real connections and end-to-end encryption, against
//! the simulated voice server: neither side speaks, one is muted and the other deafened.
use dc_callsim::server::{Ticket, VoiceServer};
use dc_voice::{Controls, Event, Join};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::mpsc;

const ROOM: (u64, u64) = (7000, 7001);

fn join(server: &Arc<VoiceServer>, user: u64) -> (Controls, mpsc::UnboundedReceiver<Event>) {
    let session_id = format!("session-{user}");
    let token = server.issue(Ticket {
        user,
        session: session_id.clone(),
        server_id: ROOM.0,
        channel_id: ROOM.1,
        label: user.to_string(),
    });
    let controls = Controls::new();
    let join = Join {
        endpoint: server.endpoint(),
        token,
        session_id,
        server_id: ROOM.0,
        channel_id: ROOM.1,
        user_id: user,
        stage: false,
        rtc_connection_id: dc_voice::rtc_connection_id(),
        report_no_route: true,
    };
    let (_task, events) = dc_voice::connect(join, &controls);
    (controls, events)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_message_crosses_an_encrypted_call_in_which_nobody_speaks() {
    dc_voice::sim::activate();
    let server = VoiceServer::start().await.unwrap();
    let (muted, _muted_events) = join(&server, 11);
    let (deaf, mut deaf_events) = join(&server, 12);
    muted.set_self_mute(true);
    deaf.set_self_deaf(true);
    let (from, to) = (muted.side_channel(), deaf.side_channel());
    let (mut back, mut heard) = (from.listen(), to.listen());
    let message: Vec<u8> = (0..3_000u32).map(|at| (at * 7) as u8).collect();
    tokio::time::timeout(Duration::from_secs(30), async {
        let mut again = tokio::time::interval(Duration::from_secs(1));
        loop {
            tokio::select! {
                _ = again.tick() => { from.send(&message); }
                got = heard.recv() => {
                    assert_eq!(got, Some((11, message.clone())));
                    break;
                }
            }
        }
        // And back, from the deafened side.
        again.reset_immediately();
        loop {
            tokio::select! {
                _ = again.tick() => { to.send(b"answer"); }
                got = back.recv() => {
                    assert_eq!(got, Some((12, b"answer".to_vec())));
                    break;
                }
            }
        }
    })
    .await
    .expect("the message arrives");
    while let Ok(event) = deaf_events.try_recv() {
        assert!(!matches!(event, Event::SpeakingChanged { speaking: true, .. }), "nobody spoke");
    }
}
