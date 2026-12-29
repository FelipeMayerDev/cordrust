use dc_shared_controller::{
    CallBinding, Gamepad, GuestMessage, HostGrant, Outcome, Peer, VirtualGamepad,
};
use std::{
    cell::RefCell,
    rc::Rc,
    time::{Duration, Instant},
};
use uuid::Uuid;

type Reports = Rc<RefCell<Vec<Gamepad>>>;

struct Output(Reports);

impl VirtualGamepad for Output {
    type Error = ();

    fn submit(&mut self, state: Gamepad) -> Result<(), ()> {
        self.0.borrow_mut().push(state);
        Ok(())
    }
}

struct Setup {
    peer: Peer,
    binding: CallBinding,
    now: Instant,
    grant: HostGrant<Output>,
    reports: Reports,
}

impl Setup {
    fn new() -> Self {
        let peer = Peer {
            account: 2,
            connection: Uuid::new_v4(),
        };
        let binding = CallBinding {
            channel: 1,
            host_voice_session: "host".into(),
            guest_voice_session: "guest".into(),
            publication: Uuid::new_v4(),
        };
        let now = Instant::now();
        let grant = HostGrant::offer(peer, binding.clone(), now);
        Self {
            peer,
            binding,
            now,
            grant,
            reports: Reports::default(),
        }
    }

    fn receive(&mut self, sender: Peer, message: GuestMessage) -> Outcome {
        self.grant
            .receive(self.now, Some(&self.binding), sender, message, || {
                Ok(Output(self.reports.clone()))
            })
            .unwrap()
    }

    fn accept(&mut self) {
        let invite = self.grant.invitation();
        assert_eq!(
            self.receive(self.peer, GuestMessage::Accept { invite }),
            Outcome::Accepted
        );
    }

    fn input(&mut self, sequence: u64) -> Outcome {
        let invite = self.grant.invitation();
        let gamepad = Gamepad {
            buttons: 1,
            ..Gamepad::default()
        };
        self.receive(
            self.peer,
            GuestMessage::State {
                invite,
                sequence,
                gamepad,
            },
        )
    }

    fn assert_neutralized(&self) {
        let reports = self.reports.borrow();
        assert_eq!(reports.len(), 3);
        assert_eq!(reports[0], Gamepad::default());
        assert_eq!(reports[1].buttons, 1);
        assert_eq!(reports[2], Gamepad::default());
    }
}

#[test]
fn requires_selected_account_connection_invite_and_acceptance() {
    let mut setup = Setup::new();
    let invite = setup.grant.invitation();
    let accept = GuestMessage::Accept { invite };
    assert_eq!(setup.input(1), Outcome::Ignored);
    let other_account = Peer {
        account: 3,
        ..setup.peer
    };
    let other_connection = Peer {
        connection: Uuid::new_v4(),
        ..setup.peer
    };
    assert_eq!(setup.receive(other_account, accept), Outcome::Ignored);
    assert_eq!(setup.receive(other_connection, accept), Outcome::Ignored);
    let wrong_invite = GuestMessage::Accept {
        invite: Uuid::new_v4(),
    };
    assert_eq!(setup.receive(setup.peer, wrong_invite), Outcome::Ignored);
    assert!(setup.reports.borrow().is_empty());
    setup.accept();
    assert_eq!(setup.receive(setup.peer, accept), Outcome::Ignored);
    assert_eq!(setup.input(1), Outcome::Applied);
    assert_eq!(setup.input(1), Outcome::Ignored);
    assert_eq!(setup.input(0), Outcome::Ignored);
}

#[test]
fn decline_and_expired_invite_are_terminal() {
    for decline in [false, true] {
        let mut setup = Setup::new();
        let invite = setup.grant.invitation();
        if decline {
            assert_eq!(
                setup.receive(setup.peer, GuestMessage::Decline { invite }),
                Outcome::Ended
            );
        } else {
            setup.now += Duration::from_secs(30);
        }
        assert_eq!(
            setup.receive(setup.peer, GuestMessage::Accept { invite }),
            Outcome::Ignored
        );
        assert!(setup.reports.borrow().is_empty());
    }
}

#[test]
fn both_revocations_disconnect_timeout_and_publication_change_clear_pressed_buttons() {
    for end in [
        "host",
        "guest",
        "disconnect",
        "timeout",
        "publication",
        "voice_session",
    ] {
        let mut setup = Setup::new();
        setup.accept();
        assert_eq!(setup.input(1), Outcome::Applied);
        match end {
            "host" => setup.grant.revoke(),
            "guest" => {
                let invite = setup.grant.invitation();
                assert_eq!(
                    setup.receive(setup.peer, GuestMessage::Revoke { invite }),
                    Outcome::Ended
                );
            }
            "disconnect" => setup.grant.check(setup.now, None),
            "timeout" => {
                assert_eq!(setup.input(1), Outcome::Ignored);
                setup
                    .grant
                    .check(setup.now + Duration::from_secs(5), Some(&setup.binding));
            }
            "publication" => setup.binding.publication = Uuid::new_v4(),
            "voice_session" => setup.binding.guest_voice_session.push('2'),
            _ => unreachable!(),
        }
        assert_eq!(setup.input(2), Outcome::Ignored);
        setup.assert_neutralized();
    }
}

#[test]
fn a_hiccup_lets_the_buttons_go_and_the_session_goes_on() {
    let mut setup = Setup::new();
    setup.accept();
    // Opening the virtual gamepad may take a while: the guest has said nothing yet, and is not gone.
    setup.now += Duration::from_secs(2);
    setup.grant.check(setup.now, Some(&setup.binding));
    assert_eq!(setup.input(1), Outcome::Applied);
    setup.now += Duration::from_millis(750);
    setup.grant.check(setup.now, Some(&setup.binding));
    setup.grant.check(setup.now, Some(&setup.binding));
    // Let go once, not at every check.
    setup.assert_neutralized();
    assert_eq!(setup.input(2), Outcome::Applied);
    assert_eq!(setup.reports.borrow().last().unwrap().buttons, 1);
}

#[test]
fn dropping_grant_neutralizes_output() {
    let mut setup = Setup::new();
    setup.accept();
    setup.input(1);
    let reports = setup.reports.clone();
    drop(setup);
    assert_eq!(reports.borrow().last(), Some(&Gamepad::default()));
}

#[test]
fn a_verified_pairing_grants_only_its_confirmed_livekit_connection() {
    use dc_shared_controller::pairing::{Pending, Transcript};
    let setup = Setup::new();
    let now = setup.now;
    let host = format!("controller-{}", Uuid::new_v4());
    let guest = format!("controller-{}", setup.peer.connection);
    let transcript = Transcript {
        room: "stream".into(),
        host_identity: host.clone(),
        guest_identity: guest.clone(),
        host_nonce: Uuid::new_v4(),
        guest_nonce: Uuid::new_v4(),
        binding: setup.binding.clone(),
    };
    let mut pending = Pending::new(transcript.clone(), &host, now).unwrap();
    assert!(pending.confirm_local(&transcript, now));
    assert!(pending.confirm_remote(&guest, &transcript, now));
    let verified = pending.finish(&transcript, now).unwrap();
    let mut grant =
        HostGrant::<Output>::offer_verified(verified, setup.peer.account, &setup.binding, now)
            .unwrap();
    let invite = grant.invitation();
    let reports = setup.reports.clone();
    let wrong = Peer {
        connection: Uuid::new_v4(),
        ..setup.peer
    };
    assert_eq!(
        grant
            .receive(
                now,
                Some(&setup.binding),
                wrong,
                GuestMessage::Accept { invite },
                || Ok(Output(reports.clone()))
            )
            .unwrap(),
        Outcome::Ignored
    );
    assert_eq!(
        grant
            .receive(
                now,
                Some(&setup.binding),
                setup.peer,
                GuestMessage::Accept { invite },
                || Ok(Output(reports.clone()))
            )
            .unwrap(),
        Outcome::Accepted
    );
}
