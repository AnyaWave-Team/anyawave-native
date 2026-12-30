//! What /hifi/stream sends, and to whom. A stream holds one of a few slots (AW_HIFI_MAX) until it is over. Who opens one
//! and takes nothing would hold it for ever: so it ends when somebody else wants the slot and this listener cannot be
//! playing any more what it got. Who plays the song, or stopped it while there is a slot for everybody, is left alone.
use aw_engine::say;
use axum::body::Bytes;
use std::{
    io,
    sync::{atomic::{AtomicBool, Ordering::Relaxed}, Arc, Mutex},
    time::{Duration, Instant},
};
use tokio::{runtime::Handle, sync::mpsc::{error::TrySendError, Receiver, Sender}};

pub type Piece = Result<Bytes, io::Error>;

/// a player that is behind by less may only have had a bad moment
const GRACE: Duration = Duration::from_secs(60);
/// and one that takes something now and then is playing, however small the song is
const STALLED: Duration = Duration::from_secs(30);
/// so long nobody stops a song who comes back to it
const LONGEST: Duration = Duration::from_secs(30 * 60);
/// who was sent away asks again some seconds later
const STILL_WANTED: Duration = Duration::from_secs(30);
/// how often a sender that waits looks at the clock
const LOOK: Duration = Duration::from_secs(1);

/// when somebody was last sent away because all slots were taken
#[derive(Default)]
pub struct Wanted(Mutex<Option<Instant>>);
impl Wanted {
    pub fn note(&self) { *self.0.lock().unwrap_or_else(|e| e.into_inner()) = Some(Instant::now()); }
    fn now(&self) -> bool { self.0.lock().unwrap_or_else(|e| e.into_inner()).is_some_and(|t| t.elapsed() < STILL_WANTED) }
}

/// May this listener go? `took` bytes in `since`, nothing any more for `still`. `least`: bytes that a second of the song has
/// at least (nearly always: so STALLED), so what it has got does not last longer than `took / least`.
fn may_go(took: u64, least: u64, since: Duration, still: Duration, wanted: bool) -> bool {
    let lasts = Duration::from_secs(took / least.max(1));
    still >= LONGEST || (wanted && still >= STALLED && since >= lasts + GRACE)
}

/// The writing end. Its clones are the same stream.
#[derive(Clone)]
pub struct Out {
    tx: Sender<Piece>,
    rt: Handle,
    wanted: Arc<Wanted>,
    least: u64,
    /// (first piece, bytes)
    pace: Arc<Mutex<(Option<Instant>, u64)>>,
    /// ended before the song did
    cut: Arc<AtomicBool>,
}

impl Out {
    /// To be called where the runtime is. `kind`: the content type, which says how many bytes a second of the song has at least.
    pub fn new(tx: Sender<Piece>, wanted: Arc<Wanted>, kind: &str) -> Self {
        let least = match kind { "audio/wav" => 40_000, "audio/aac" => 6_000, _ => 20_000 };
        Out { tx, rt: Handle::current(), wanted, least, pace: Arc::default(), cut: Arc::default() }
    }

    /// for `body`
    pub fn cut(&self) -> Arc<AtomicBool> { self.cut.clone() }

    /// Waits for room. false: the listener left, or had to.
    pub fn send(&self, piece: Piece) -> bool {
        if self.cut.load(Relaxed) { return false; }
        let len = piece.as_ref().map_or(0, |b| b.len() as u64);
        let (since, took) = {
            let mut p = self.pace.lock().unwrap_or_else(|e| e.into_inner());
            let t = *p.0.get_or_insert_with(Instant::now);
            let took = p.1;
            p.1 += len;
            (t, took)
        };
        let piece = match self.tx.try_send(piece) {
            Ok(()) => return true,
            Err(TrySendError::Closed(_)) => return false,
            Err(TrySendError::Full(p)) => p,
        };
        let still = Instant::now();
        loop {
            match self.rt.block_on(async { tokio::time::timeout(LOOK, self.tx.reserve()).await }) {
                Ok(Ok(room)) => { room.send(piece); return true; }
                Ok(Err(_)) => return false,
                Err(_) if may_go(took, self.least, since.elapsed(), still.elapsed(), self.wanted.now()) => {
                    self.cut.store(true, Relaxed);
                    let s = still.elapsed().as_secs();
                    tracing::info!(icon = "🎧", easy = %say!(en: "A hi-fi listener took nothing for {s} seconds and makes room for others", th: "ผู้ฟัง Hi-fi รายหนึ่งไม่รับเสียงมา {s} วินาทีแล้ว จึงคืนช่องให้คนอื่น", es: "Un oyente hi-fi no recibió nada en {s} segundos y deja su lugar a otros"), "hifi: a listener took nothing for {s} s, its slot is free again");
                    return false;
                }
                Err(_) => {}
            }
        }
    }
}

impl io::Write for Out {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if self.send(Ok(Bytes::copy_from_slice(buf))) { Ok(buf.len()) } else { Err(io::Error::new(io::ErrorKind::BrokenPipe, "client closed")) }
    }
    fn flush(&mut self) -> io::Result<()> { Ok(()) }
}

/// The answer's body. A stream that was cut ends with an error, so that nobody takes it for the whole song.
pub fn body(rx: Receiver<Piece>, cut: Arc<AtomicBool>) -> axum::body::Body {
    axum::body::Body::from_stream(futures_util::stream::unfold((rx, cut), |(mut rx, cut)| async move {
        match rx.recv().await {
            Some(p) => Some((p, (rx, cut))),
            None if cut.swap(false, Relaxed) => Some((Err(io::Error::other("the listener took nothing any more")), (rx, cut))),
            None => None,
        }
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    fn s(n: u64) -> Duration { Duration::from_secs(n) }

    #[test]
    fn who_plays_the_song_is_never_sent_away() {
        // 100 s of FLAC are there after 10 s: the player has enough and takes nothing for a while
        let took = 100 * 90_000;
        for t in [40, 100, 150] { assert!(!may_go(took, 20_000, s(t), s(t - 10), true), "{t}"); }
        // stopped by its listener: it may stay while nobody else wants the slot
        assert!(!may_go(took, 20_000, s(1200), s(1190), false));
        assert!(may_go(took, 20_000, s(1200), s(1190), true));
        assert!(may_go(took, 20_000, s(2000), s(1801), false));
    }

    #[test]
    fn who_takes_nothing_goes_when_somebody_waits() {
        assert!(!may_go(200_000, 20_000, s(60), s(59), true));
        assert!(may_go(200_000, 20_000, s(71), s(70), true));
        assert!(!may_go(200_000, 20_000, s(71), s(70), false));
    }

    #[test]
    fn a_song_with_few_bytes_is_not_taken_for_a_stalled_one() {
        // 3 KB a second: a piece of 32 KB every ten seconds
        assert!(!may_go(3_000 * 200, 20_000, s(200), s(11), true));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_stream_that_was_cut_does_not_look_complete() {
        for cut in [false, true] {
            let (tx, rx) = tokio::sync::mpsc::channel(8);
            let out = Out::new(tx, Arc::default(), "audio/flac");
            let b = body(rx, out.cut());
            let sent = tokio::task::spawn_blocking(move || {
                let ok = out.send(Ok(Bytes::from_static(b"song")));
                out.cut.store(cut, Relaxed);
                ok
            }).await.unwrap();
            assert!(sent);
            assert_eq!(axum::body::to_bytes(b, 100).await.is_err(), cut);
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_full_channel_is_waited_for_and_a_listener_that_left_is_noticed() {
        let (tx, mut rx) = tokio::sync::mpsc::channel(1);
        let out = Out::new(tx, Arc::default(), "audio/flac");
        let writer = tokio::task::spawn_blocking(move || (0..3).map(|_| out.send(Ok(Bytes::from_static(b"x")))).collect::<Vec<_>>());
        tokio::time::sleep(Duration::from_millis(1300)).await;
        assert!(rx.recv().await.is_some());
        tokio::time::sleep(Duration::from_millis(100)).await;
        drop(rx);
        assert_eq!(writer.await.unwrap(), [true, true, false]);
    }
}
