//! Small messages between the Cordrust clients of a call, inside the voice stream itself: no server of ours, no chat
//! message, and end-to-end encrypted wherever the call is. The P2P share plugin finds its peers through it.
//!
//! A message rides in the padding of an Opus packet (RFC 6716, section 3.2.5), which every decoder skips: a client
//! that knows nothing of this hears the packet as it always was. While we speak it goes along with the voice; while we
//! do not, with a frame of silence. Delivery is a voice packet's: a message may be lost, and whoever sends it repeats
//! it until it is answered.

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, MutexGuard, PoisonError};

use tokio::sync::mpsc;

/// What opens our padding. The first byte reads as an unknown long extension (id 118) to a decoder that looks for
/// Opus extensions in the padding, which it skips to the end.
const MARK: [u8; 7] = *b"\xECCDRSC1";
/// The mark, then the message's number (two bytes), this piece's index and how many there are.
const HEADER: usize = MARK.len() + 4;
/// Bytes of a message in one packet.
const PIECE: usize = 500;
/// Pieces of one message.
const PIECES: usize = 32;
/// The longest message.
pub const MESSAGE_MAX: usize = PIECE * PIECES;
/// The largest Opus packet that goes out with a piece in it: the RTP and encryption around it stay under any usual MTU.
const PACKET_MAX: usize = 1_200;
/// Pieces waiting to go out: 5 s of them. A message that does not fit is dropped whole.
const QUEUE: usize = 256;

/// The side channel of one call, shared by its connections.
#[derive(Default)]
pub struct SideChannel {
    /// Someone listens: with nobody, nothing is sent and no packet is looked at.
    open: AtomicBool,
    inner: Mutex<Inner>,
}

#[derive(Default)]
struct Inner {
    listener: Option<mpsc::UnboundedSender<(u64, Vec<u8>)>>,
    outgoing: VecDeque<Vec<u8>>,
    sent: u16,
    /// The message each member is in the middle of.
    partial: HashMap<u64, Partial>,
}

struct Partial {
    id: u16,
    pieces: Vec<Option<Vec<u8>>>,
}

impl SideChannel {
    fn inner(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Opens the channel: every message a member of the call sends arrives here with the member's id, which the call
    /// itself vouches for. It closes when the receiver is dropped; a later call replaces it.
    pub fn listen(&self) -> mpsc::UnboundedReceiver<(u64, Vec<u8>)> {
        let (listener, receiver) = mpsc::unbounded_channel();
        let mut inner = self.inner();
        *inner = Inner {
            listener: Some(listener),
            sent: rand::random(),
            ..Inner::default()
        };
        self.open.store(true, Ordering::Release);
        receiver
    }

    /// Queues a message for everyone in the call. False when it is too long, the queue is full or nobody listens here.
    pub fn send(&self, message: &[u8]) -> bool {
        let count = message.len().div_ceil(PIECE);
        if !self.is_open() || count == 0 || count > PIECES {
            return false;
        }
        let mut inner = self.inner();
        if inner.listener.as_ref().is_none_or(mpsc::UnboundedSender::is_closed) {
            self.open.store(false, Ordering::Release);
            *inner = Inner::default();
            return false;
        }
        if inner.outgoing.len() + count > QUEUE {
            return false;
        }
        inner.sent = inner.sent.wrapping_add(1);
        let id = inner.sent.to_be_bytes();
        for (index, piece) in message.chunks(PIECE).enumerate() {
            let mut data = Vec::with_capacity(HEADER + piece.len());
            data.extend_from_slice(&MARK);
            data.extend_from_slice(&id);
            data.extend_from_slice(&[index as u8, count as u8]);
            data.extend_from_slice(piece);
            inner.outgoing.push_back(data);
        }
        true
    }

    /// Whether something waits to go out.
    pub fn pending(&self) -> bool {
        self.is_open() && !self.inner().outgoing.is_empty()
    }

    pub(crate) fn is_open(&self) -> bool {
        self.open.load(Ordering::Acquire)
    }

    /// `opus` with the next piece in its padding; `None` when nothing waits or the packet has no room for it.
    pub fn carry(&self, opus: &[u8]) -> Option<Vec<u8>> {
        if !self.is_open() {
            return None;
        }
        let mut inner = self.inner();
        let packet = pad(opus, inner.outgoing.front()?)?;
        inner.outgoing.pop_front();
        Some(packet)
    }

    /// Takes a piece out of `user`'s packet: the packet as it was before, or `None` when it carries nothing of ours.
    pub fn take(&self, user: u64, packet: &[u8]) -> Option<Vec<u8>> {
        if !self.is_open() {
            return None;
        }
        let (opus, data) = unpad(packet)?;
        self.piece(user, data);
        Some(opus)
    }

    fn piece(&self, user: u64, data: &[u8]) {
        let &[high, low, index, count, ref piece @ ..] = data else {
            return;
        };
        let (index, count) = (usize::from(index), usize::from(count));
        if index >= count || count > PIECES || piece.len() > PIECE {
            return;
        }
        let id = u16::from_be_bytes([high, low]);
        let mut inner = self.inner();
        let partial = inner.partial.entry(user).or_insert_with(|| Partial { id, pieces: Vec::new() });
        if partial.id != id || partial.pieces.len() != count {
            *partial = Partial { id, pieces: vec![None; count] };
        }
        partial.pieces[index] = Some(piece.to_vec());
        if partial.pieces.iter().any(Option::is_none) {
            return;
        }
        let message = partial.pieces.drain(..).flatten().flatten().collect();
        inner.partial.remove(&user);
        if inner.listener.as_ref().is_some_and(|listener| listener.send((user, message)).is_err()) {
            self.open.store(false, Ordering::Release);
            *inner = Inner::default();
        }
    }
}

/// A one-frame packet (code 0, what our encoder makes and what silence is) as the same frame in a code 3 packet with
/// `data` as its padding.
fn pad(opus: &[u8], data: &[u8]) -> Option<Vec<u8>> {
    let (&toc, frame) = opus.split_first()?;
    if toc & 3 != 0 || opus.len() + data.len() > PACKET_MAX {
        return None;
    }
    let mut packet = Vec::with_capacity(opus.len() + data.len() + 8);
    // Constant bit rate, padding, one frame.
    packet.extend_from_slice(&[toc | 3, 0x41]);
    // Each 255 stands for 254 bytes and says another length byte follows.
    let mut left = data.len();
    while left > 254 {
        packet.push(255);
        left -= 254;
    }
    packet.push(left as u8);
    packet.extend_from_slice(frame);
    packet.extend_from_slice(data);
    Some(packet)
}

/// Undoes [`pad`] when the padding is ours: the packet it was, and the data after the mark.
fn unpad(packet: &[u8]) -> Option<(Vec<u8>, &[u8])> {
    let &[toc, 0x41, ref rest @ ..] = packet else {
        return None;
    };
    if toc & 3 != 3 {
        return None;
    }
    let (mut rest, mut length) = (rest, 0usize);
    loop {
        let (&byte, after) = rest.split_first()?;
        rest = after;
        if byte < 255 {
            length += usize::from(byte);
            break;
        }
        length += 254;
    }
    let (frame, padding) = rest.split_at_checked(rest.len().checked_sub(length)?)?;
    let data = padding.strip_prefix(&MARK)?;
    let mut opus = Vec::with_capacity(1 + frame.len());
    opus.push(toc & !3);
    opus.extend_from_slice(frame);
    Some((opus, data))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn encoded() -> Vec<u8> {
        let mut encoder =
            opus2::Encoder::new(48_000, opus2::Channels::Stereo, opus2::Application::Voip).unwrap();
        let pcm: Vec<f32> = (0..1920).map(|at| (at as f32 * 0.05).sin() * 0.4).collect();
        let mut out = [0u8; 1275];
        let length = encoder.encode_float(&pcm, &mut out).unwrap();
        out[..length].to_vec()
    }

    /// What a client that knows nothing of the channel hears: the same samples.
    #[test]
    fn a_decoder_hears_the_packet_as_it_was() {
        for opus in [encoded(), davey::OPUS_SILENCE_PACKET.to_vec()] {
            for length in [HEADER, 253, 254, 255, 508, 509, HEADER + PIECE] {
                let mut data = MARK.to_vec();
                data.resize(length, 0xA5);
                let packet = pad(&opus, &data).unwrap();
                let hear = |packet: &[u8]| {
                    let mut decoder = opus2::Decoder::new(48_000, opus2::Channels::Stereo).unwrap();
                    let mut pcm = vec![0f32; 1920];
                    assert_eq!(decoder.decode_float(packet, &mut pcm, false).unwrap(), 960);
                    pcm
                };
                assert_eq!(hear(&packet), hear(&opus));
                assert_eq!(unpad(&packet), Some((opus.clone(), &data[MARK.len()..])));
            }
        }
    }

    #[test]
    fn a_long_message_arrives_whole_and_a_lost_piece_costs_only_its_message() {
        let (from, to) = (SideChannel::default(), SideChannel::default());
        let _open = from.listen();
        let mut heard = to.listen();
        let message: Vec<u8> = (0..PIECE * 3 + 7).map(|at| at as u8).collect();
        let packets = || {
            assert!(from.send(&message));
            std::iter::from_fn(|| from.carry(&davey::OPUS_SILENCE_PACKET)).collect::<Vec<_>>()
        };
        for packet in &packets()[1..] {
            assert_eq!(to.take(7, packet).unwrap(), davey::OPUS_SILENCE_PACKET);
        }
        assert!(heard.try_recv().is_err());
        for packet in packets().iter().rev() {
            to.take(7, packet).unwrap();
        }
        assert_eq!(heard.try_recv().unwrap(), (7, message));
        assert!(!from.pending());
    }

    #[test]
    fn packets_of_others_pass_and_broken_ones_do_no_harm() {
        let channel = SideChannel::default();
        assert!(!channel.send(b"closed"));
        assert!(channel.carry(&davey::OPUS_SILENCE_PACKET).is_none());
        let mut heard = channel.listen();
        assert!(!channel.send(&vec![0; MESSAGE_MAX + 1]));
        assert!(channel.take(1, &encoded()).is_none());
        for broken in [&[][..], &[0xFB], &[0xFB, 0x41], &[0xFB, 0x41, 255], &[0xFB, 0x41, 9, 1]] {
            assert!(channel.take(1, broken).is_none());
        }
        // An index past the count, no count, too many pieces, and a header cut short.
        for header in [&[0, 0, 2, 2][..], &[0, 0, 0, 0], &[0, 0, 0, 255], &[0, 0]] {
            let data = [&MARK[..], header].concat();
            channel.take(1, &pad(&davey::OPUS_SILENCE_PACKET, &data).unwrap());
        }
        assert!(heard.try_recv().is_err());
    }
}
