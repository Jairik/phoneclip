//! Session token, single-use upload state machine, and the lifecycle
//! controller shared by the terminal and window front-ends.

use std::io;
use std::sync::atomic::{AtomicU8, Ordering};
use std::time::{Duration, Instant};

/// 128 bits of CSPRNG output.
pub const TOKEN_BYTES: usize = 16;

/// How long an upload that is already in progress may run past the deadline.
pub const UPLOAD_GRACE: Duration = Duration::from_secs(60);

/// Fill `buf` from the kernel CSPRNG (getrandom(2), blocking until seeded).
pub fn random_bytes(buf: &mut [u8]) -> io::Result<()> {
    let mut filled = 0;
    while filled < buf.len() {
        // SAFETY: pointer/len describe the unfilled tail of `buf`.
        let n =
            unsafe { libc::getrandom(buf[filled..].as_mut_ptr().cast(), buf.len() - filled, 0) };
        if n < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(err);
        }
        filled += n as usize;
    }
    Ok(())
}

/// URL-safe base64 without padding.
pub fn base64url(data: &[u8]) -> String {
    const A: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for chunk in data.chunks(3) {
        let b = [
            chunk[0],
            *chunk.get(1).unwrap_or(&0),
            *chunk.get(2).unwrap_or(&0),
        ];
        let n = (u32::from(b[0]) << 16) | (u32::from(b[1]) << 8) | u32::from(b[2]);
        let chars = chunk.len() + 1;
        for i in 0..chars {
            out.push(A[((n >> (18 - 6 * i)) & 63) as usize] as char);
        }
    }
    out
}

pub fn generate_token() -> io::Result<String> {
    let mut buf = [0u8; TOKEN_BYTES];
    random_bytes(&mut buf)?;
    Ok(base64url(&buf))
}

/// Constant-time comparison (length is not secret: tokens are fixed-size).
pub fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b) {
        diff |= x ^ y;
    }
    // Prevent the optimiser from short-circuiting the loop.
    std::hint::black_box(diff) == 0
}

const OPEN: u8 = 0;
const BUSY: u8 = 1;
const CONSUMED: u8 = 2;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClaimError {
    /// Another upload is being processed right now.
    Busy,
    /// The single-use session already delivered an image.
    Consumed,
    Expired,
}

pub struct Session {
    token: String,
    deadline: Instant,
    multi: bool,
    state: AtomicU8,
}

impl Session {
    pub fn new(timeout: Duration, multi: bool) -> io::Result<Self> {
        Ok(Self::with_token(generate_token()?, timeout, multi))
    }

    pub fn with_token(token: String, timeout: Duration, multi: bool) -> Self {
        Session {
            token,
            deadline: Instant::now() + timeout,
            multi,
            state: AtomicU8::new(OPEN),
        }
    }

    pub fn token(&self) -> &str {
        &self.token
    }

    pub fn deadline(&self) -> Instant {
        self.deadline
    }

    pub fn multi(&self) -> bool {
        self.multi
    }

    pub fn check_token(&self, candidate: &str) -> bool {
        ct_eq(self.token.as_bytes(), candidate.as_bytes())
    }

    pub fn is_expired(&self, now: Instant) -> bool {
        now >= self.deadline
    }

    pub fn is_consumed(&self) -> bool {
        self.state.load(Ordering::Acquire) == CONSUMED
    }

    pub fn upload_in_progress(&self) -> bool {
        self.state.load(Ordering::Acquire) == BUSY
    }

    /// Atomically reserve the session for one upload. Exactly one concurrent
    /// caller wins; the rest get `Busy`.
    pub fn try_claim(&self) -> Result<Claim<'_>, ClaimError> {
        if self.is_expired(Instant::now()) {
            return Err(ClaimError::Expired);
        }
        match self
            .state
            .compare_exchange(OPEN, BUSY, Ordering::AcqRel, Ordering::Acquire)
        {
            Ok(_) => Ok(Claim {
                session: self,
                done: false,
            }),
            Err(CONSUMED) => Err(ClaimError::Consumed),
            Err(_) => Err(ClaimError::Busy),
        }
    }
}

/// An exclusive upload reservation. Dropping it without `commit` (failed or
/// rejected upload) re-opens the session so the user can retry.
pub struct Claim<'a> {
    session: &'a Session,
    done: bool,
}

impl Claim<'_> {
    /// Mark the upload as delivered: single-use sessions become consumed.
    pub fn commit(mut self) {
        let next = if self.session.multi { OPEN } else { CONSUMED };
        self.session.state.store(next, Ordering::Release);
        self.done = true;
    }
}

impl Drop for Claim<'_> {
    fn drop(&mut self) {
        if !self.done {
            self.session.state.store(OPEN, Ordering::Release);
        }
    }
}

/// Progress notifications from the server to the front-end.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Event {
    PageOpened,
    UploadStarted,
    /// Image is on the clipboard. `mime` is what was offered.
    Copied {
        mime: &'static str,
        bytes: usize,
    },
    UploadFailed(String),
    /// Unrecoverable server error (e.g. accept() failed).
    Fatal(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// Number of images copied (≥1).
    Copied(u32),
    Cancelled,
    /// Expired; number of images copied before expiry (multi mode).
    Expired(u32),
    Failed(String),
}

/// Decides when a session is over. Pure logic, front-end agnostic.
pub struct Controller {
    multi: bool,
    deadline: Instant,
    copies: u32,
    pub status: String,
}

impl Controller {
    pub fn new(session: &Session) -> Self {
        Controller {
            multi: session.multi(),
            deadline: session.deadline(),
            copies: 0,
            status: "Waiting for phone…".into(),
        }
    }

    pub fn copies(&self) -> u32 {
        self.copies
    }

    pub fn on_event(&mut self, ev: &Event) -> Option<Outcome> {
        match ev {
            Event::PageOpened => {
                if self.copies == 0 {
                    self.status = "Phone connected".into();
                }
                None
            }
            Event::UploadStarted => {
                self.status = "Receiving image…".into();
                None
            }
            Event::Copied { .. } => {
                self.copies += 1;
                if self.multi {
                    self.status = format!("Copied {} image(s)", self.copies);
                    None
                } else {
                    self.status = "Copied!".into();
                    Some(Outcome::Copied(self.copies))
                }
            }
            Event::UploadFailed(msg) => {
                self.status = format!("Failed: {msg}");
                None
            }
            Event::Fatal(msg) => Some(Outcome::Failed(msg.clone())),
        }
    }

    /// Check the deadline. An upload already in progress gets a grace period
    /// so a slow transfer that started in time is not cut off mid-response.
    pub fn on_tick(&self, now: Instant, upload_in_progress: bool) -> Option<Outcome> {
        if now < self.deadline {
            return None;
        }
        if upload_in_progress && now < self.deadline + UPLOAD_GRACE {
            return None;
        }
        Some(if self.multi && self.copies > 0 {
            Outcome::Copied(self.copies)
        } else {
            Outcome::Expired(self.copies)
        })
    }

    pub fn remaining(&self, now: Instant) -> Duration {
        self.deadline.saturating_duration_since(now)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;
    use std::sync::{Arc, Barrier};

    #[test]
    fn token_has_128_bits_and_is_url_safe() {
        let t = generate_token().unwrap();
        assert_eq!(t.len(), 22); // ceil(128/6)
        assert!(
            t.bytes()
                .all(|c| c.is_ascii_alphanumeric() || c == b'-' || c == b'_')
        );
    }

    #[test]
    fn tokens_are_unique() {
        let set: HashSet<_> = (0..1000).map(|_| generate_token().unwrap()).collect();
        assert_eq!(set.len(), 1000);
    }

    #[test]
    fn base64url_vectors() {
        assert_eq!(base64url(b""), "");
        assert_eq!(base64url(b"f"), "Zg");
        assert_eq!(base64url(b"fo"), "Zm8");
        assert_eq!(base64url(b"foo"), "Zm9v");
        assert_eq!(base64url(&[0xfb, 0xff]), "-_8");
    }

    #[test]
    fn token_validation() {
        let s = Session::with_token("abc".into(), Duration::from_secs(5), false);
        assert!(s.check_token("abc"));
        assert!(!s.check_token("abd"));
        assert!(!s.check_token("ab"));
        assert!(!s.check_token(""));
    }

    #[test]
    fn expired_session_rejects_claims() {
        let s = Session::with_token("t".into(), Duration::ZERO, false);
        assert!(s.is_expired(Instant::now()));
        assert_eq!(s.try_claim().err(), Some(ClaimError::Expired));
    }

    #[test]
    fn single_use_enforced() {
        let s = Session::with_token("t".into(), Duration::from_secs(5), false);
        let c = s.try_claim().unwrap();
        assert_eq!(s.try_claim().err(), Some(ClaimError::Busy));
        c.commit();
        assert_eq!(s.try_claim().err(), Some(ClaimError::Consumed));
        assert!(s.is_consumed());
    }

    #[test]
    fn failed_upload_reopens_session() {
        let s = Session::with_token("t".into(), Duration::from_secs(5), false);
        drop(s.try_claim().unwrap());
        assert!(s.try_claim().is_ok());
    }

    #[test]
    fn multi_mode_reopens_after_commit() {
        let s = Session::with_token("t".into(), Duration::from_secs(5), true);
        s.try_claim().unwrap().commit();
        s.try_claim().unwrap().commit();
        assert!(!s.is_consumed());
    }

    #[test]
    fn concurrent_claims_have_one_winner() {
        let s = Arc::new(Session::with_token(
            "t".into(),
            Duration::from_secs(5),
            false,
        ));
        let n = 16;
        let barrier = Arc::new(Barrier::new(n));
        let handles: Vec<_> = (0..n)
            .map(|_| {
                let (s, b) = (s.clone(), barrier.clone());
                std::thread::spawn(move || {
                    b.wait();
                    match s.try_claim() {
                        Ok(c) => {
                            std::thread::sleep(Duration::from_millis(20));
                            c.commit();
                            true
                        }
                        Err(_) => false,
                    }
                })
            })
            .collect();
        let wins = handles
            .into_iter()
            .map(|h| h.join().unwrap())
            .filter(|w| *w)
            .count();
        assert_eq!(wins, 1);
    }

    #[test]
    fn controller_single_mode_finishes_on_copy() {
        let s = Session::with_token("t".into(), Duration::from_secs(5), false);
        let mut c = Controller::new(&s);
        assert_eq!(c.on_event(&Event::PageOpened), None);
        assert_eq!(
            c.on_event(&Event::Copied {
                mime: "image/png",
                bytes: 1
            }),
            Some(Outcome::Copied(1))
        );
    }

    #[test]
    fn controller_expiry_and_grace() {
        let s = Session::with_token("t".into(), Duration::from_secs(1), false);
        let c = Controller::new(&s);
        let now = Instant::now();
        assert_eq!(c.on_tick(now, false), None);
        let late = s.deadline() + Duration::from_millis(1);
        assert_eq!(c.on_tick(late, false), Some(Outcome::Expired(0)));
        assert_eq!(c.on_tick(late, true), None, "in-flight upload gets grace");
        let very_late = s.deadline() + UPLOAD_GRACE;
        assert_eq!(c.on_tick(very_late, true), Some(Outcome::Expired(0)));
    }

    #[test]
    fn controller_multi_mode_counts() {
        let s = Session::with_token("t".into(), Duration::from_secs(1), true);
        let mut c = Controller::new(&s);
        assert_eq!(
            c.on_event(&Event::Copied {
                mime: "image/png",
                bytes: 1
            }),
            None
        );
        assert_eq!(
            c.on_event(&Event::Copied {
                mime: "image/png",
                bytes: 1
            }),
            None
        );
        let late = s.deadline() + Duration::from_millis(1);
        assert_eq!(c.on_tick(late, false), Some(Outcome::Copied(2)));
    }
}
