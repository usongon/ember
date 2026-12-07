//! One outstanding command per authenticated helper connection. Closing a
//! timed-out session makes the helper restore sleep and discards delayed ACKs.
use ember_proto::{codec, HelperMsg, HelperStatus};
use std::io::Write;
use std::net::Shutdown;
use std::os::unix::net::UnixStream;
use std::time::{Duration, Instant};

const ACK_TIMEOUT: Duration = Duration::from_secs(4);
const RETRY_DELAY: Duration = Duration::from_secs(2);

#[derive(Default)]
pub struct HelperLink {
    generation: u64,
    writer: Option<UnixStream>,
    pub status: HelperStatus,
    applied: Option<bool>,
    owned: bool,
    pending: Option<(bool, Instant)>,
    retry: Option<(bool, Instant)>,
}

impl HelperLink {
    pub fn connect(&mut self, generation: u64, version: String, build: Option<u32>, writer: UnixStream) {
        if generation <= self.generation {
            let _ = writer.shutdown(Shutdown::Both);
            return;
        }
        self.disconnect(None);
        self.generation = generation;
        self.writer = Some(writer);
        self.status = HelperStatus { connected: true, version: Some(version), build, ..Default::default() };
    }

    fn disconnect(&mut self, error: Option<String>) {
        if let Some(writer) = self.writer.take() {
            let _ = writer.shutdown(Shutdown::Both);
        }
        self.applied = None;
        self.owned = false;
        self.pending = None;
        self.retry = None;
        self.status = HelperStatus { last_error: error, ..Default::default() };
    }

    pub fn eof(&mut self, generation: u64) {
        if self.generation == generation && self.status.connected {
            self.disconnect(Some("连接已断开".into()));
        }
    }

    /// Returns true once for a verified release of this connection's own lid hold.
    pub fn ack(&mut self, generation: u64, actual: Option<bool>, error: Option<String>, now: Instant) -> bool {
        if generation != self.generation { return false; }
        let Some((requested, deadline)) = self.pending.take() else { return false };
        if now >= deadline {
            self.disconnect(Some("等待 helper 确认超时".into()));
            return false;
        }
        self.status.actual = actual;
        let error = error.or_else(|| (actual != Some(requested)).then(|| format!("SleepDisabled 读回值 {actual:?}，期望 {requested}")));
        self.status.last_error = error;
        if self.status.last_error.is_some() {
            self.applied = None;
            self.retry = Some((requested, now + RETRY_DELAY));
        } else {
            let released = self.owned && !requested;
            self.owned = requested;
            self.applied = Some(requested);
            self.retry = None;
            return released;
        }
        false
    }

    /// Catch changes made outside the helper between acknowledged transitions.
    pub fn observe(&mut self, actual: Option<bool>) {
        if !self.status.connected || self.pending.is_some() { return; }
        self.status.actual = actual;
        if self.applied.is_some() && self.applied != actual {
            self.owned = false;
            self.applied = None;
            self.status.last_error = Some("SleepDisabled 与上次确认值不一致或无法读取".into());
        }
    }

    pub fn deadline(&self) -> Option<Instant> {
        self.pending.or(self.retry).map(|(_, at)| at)
    }

    pub fn sync(&mut self, desired: bool, now: Instant) {
        if !self.status.connected { return; }
        if let Some((requested, deadline)) = self.pending {
            if requested != desired || now >= deadline {
                self.disconnect(Some(if requested != desired { "目标已改变，重新连接" } else { "等待 helper 确认超时" }.into()));
            }
            return;
        }
        if self.applied == Some(desired) || self.retry.is_some_and(|(last, at)| last == desired && now < at) { return; }
        self.retry = None;
        let writer = self.writer.as_mut().expect("connected helper");
        let line = codec::encode_line(&HelperMsg::SetSleep { disabled: desired });
        match writer.write_all(line.as_bytes()) {
            Ok(()) => {
                self.pending = Some((desired, now + ACK_TIMEOUT));
                self.applied = None;
                self.status.actual = None;
            }
            Err(e) => self.disconnect(Some(format!("写入 helper 失败：{e}"))),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader};
    #[test]
    fn only_an_owned_and_verified_release_qualifies_for_lid_sleep() {
        let mut link = HelperLink::default();
        let (writer, _peer) = UnixStream::pair().unwrap();
        let t = Instant::now();
        link.connect(1, "same-version".into(), Some(ember_proto::BACKEND_BUILD), writer);
        link.sync(false, t);
        assert!(!link.ack(1, Some(false), None, t)); // Startup clears the setting.
        link.sync(true, t);
        assert!(!link.ack(1, Some(true), None, t));
        link.sync(false, t);
        assert!(!link.ack(0, Some(false), None, t)); // Retired connection.
        assert!(!link.ack(1, None, None, t)); // No read-back.
        let later = t + RETRY_DELAY;
        link.sync(false, later);
        assert!(link.ack(1, Some(false), None, later));
        assert!(!link.ack(1, Some(false), None, later)); // Exactly once.
        link.sync(true, later);
        link.ack(1, Some(true), None, later);
        link.observe(Some(false)); // Another actor released it.
        link.sync(false, later);
        assert!(!link.ack(1, Some(false), None, later));
    }

    #[test]
    fn failed_or_wrong_ack_retries_with_backoff_and_stale_ack_is_ignored() {
        let mut link = HelperLink::default();
        let (writer, peer) = UnixStream::pair().unwrap();
        let mut lines = BufReader::new(peer).lines();
        link.connect(2, "2".into(), Some(ember_proto::BACKEND_BUILD), writer);
        assert_eq!(link.status.build, Some(ember_proto::BACKEND_BUILD));
        let start = Instant::now();
        link.sync(true, start);
        assert_eq!(codec::decode_line::<HelperMsg>(&lines.next().unwrap().unwrap()).unwrap(), HelperMsg::SetSleep { disabled: true });
        link.ack(1, Some(true), None, start);
        link.eof(1);
        assert!(link.status.connected && link.status.actual.is_none());
        link.ack(2, Some(false), None, start);
        assert!(link.status.last_error.is_some());
        link.sync(true, start);
        assert!(link.pending.is_none());
        link.sync(true, start + RETRY_DELAY);
        assert!(link.pending.is_some());
        link.ack(2, Some(true), Some("write failed".into()), start + RETRY_DELAY);
        assert!(link.applied.is_none());
        link.sync(true, start + RETRY_DELAY * 2);
        link.ack(2, Some(true), None, start + RETRY_DELAY * 2);
        assert_eq!(link.applied, Some(true));
        assert!(link.status.last_error.is_none());
        link.observe(Some(false));
        assert!(link.applied.is_none());
    }
    #[test]
    fn delayed_ack_after_deadline_cannot_claim_success() {
        let mut link = HelperLink::default();
        let (writer, _peer) = UnixStream::pair().unwrap();
        link.connect(1, "1".into(), Some(ember_proto::BACKEND_BUILD), writer);
        let t = Instant::now();
        link.sync(true, t);
        link.ack(1, Some(true), None, t + ACK_TIMEOUT);
        assert!(!link.status.connected && link.status.actual.is_none());
    }
    #[test]
    fn clearing_a_previous_system_hold_requires_a_verified_false_ack() {
        let mut link = HelperLink::default();
        let (writer, peer) = UnixStream::pair().unwrap();
        let mut lines = BufReader::new(peer).lines();
        link.connect(1, "1".into(), Some(ember_proto::BACKEND_BUILD), writer);
        let t = Instant::now();
        link.observe(Some(true));
        link.sync(false, t);
        assert_eq!(codec::decode_line::<HelperMsg>(&lines.next().unwrap().unwrap()).unwrap(), HelperMsg::SetSleep { disabled: false });
        link.ack(1, Some(true), None, t);
        assert_eq!(link.applied, None);
        link.sync(false, t + RETRY_DELAY);
        assert_eq!(codec::decode_line::<HelperMsg>(&lines.next().unwrap().unwrap()).unwrap(), HelperMsg::SetSleep { disabled: false });
        link.ack(1, Some(false), None, t + RETRY_DELAY);
        assert_eq!(link.applied, Some(false));
        assert_eq!(link.status.actual, Some(false));
    }
    #[test]
    fn timeout_invalidates_session_and_late_ack_cannot_confirm_reconnect() {
        let mut link = HelperLink::default();
        let (writer, _peer) = UnixStream::pair().unwrap();
        link.connect(1, "1".into(), Some(ember_proto::BACKEND_BUILD), writer);
        let start = Instant::now();
        link.sync(false, start);
        link.sync(false, start + ACK_TIMEOUT);
        assert!(!link.status.connected && link.status.version.is_none());
        let (writer, _new_peer) = UnixStream::pair().unwrap();
        link.connect(2, "2".into(), Some(ember_proto::BACKEND_BUILD), writer);
        link.sync(false, start + ACK_TIMEOUT);
        link.ack(1, Some(false), None, start + ACK_TIMEOUT);
        assert!(link.status.actual.is_none() && link.pending.is_some());
    }
}
