//! Open handshakes and document identity, separate from viewport/query tickets.
pub use paperflow_edit::session::{Advanced, Key, ViewGuard};
use std::sync::Mutex;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OpenTicket {
    pub generation: u64,
    pub serial: u64,
}
impl OpenTicket {
    pub fn new(generation: u64) -> Self {
        static NEXT: Mutex<u64> = Mutex::new(1);
        let mut next = NEXT.lock().expect("open request identity lock poisoned");
        let serial = *next;
        *next = serial
            .checked_add(1)
            .expect("open request identity exhausted");
        Self { generation, serial }
    }
}

/// Initial Opened/Failed is accepted only for its pending request. All later
/// responses are checked by ViewGuard; an old Opened cannot rebind a live tab.
pub struct VersionState {
    ticket: OpenTicket,
    key: Option<Key>,
    pub guard: ViewGuard,
    awaiting: bool,
}
impl Default for VersionState {
    fn default() -> Self {
        Self::new(0)
    }
}
impl VersionState {
    pub fn new(generation: u64) -> Self {
        Self {
            ticket: OpenTicket::new(generation),
            key: None,
            guard: ViewGuard::default(),
            awaiting: true,
        }
    }
    pub fn ticket(&self) -> OpenTicket {
        self.ticket
    }
    pub fn key(&self) -> Option<Key> {
        self.key
    }
    pub fn retry(&mut self) {
        self.guard.close();
        self.key = None;
        self.ticket = OpenTicket::new(self.ticket.generation);
        self.awaiting = true;
    }
    pub fn bind(&mut self, ticket: OpenTicket, key: Key) -> bool {
        if !self.awaiting || self.ticket != ticket || key.session != ticket.generation {
            return false;
        }
        self.key = Some(key);
        self.guard.bind(key);
        self.awaiting = false;
        true
    }
    pub fn fail(&mut self, ticket: OpenTicket) -> bool {
        if !self.awaiting || self.ticket != ticket {
            return false;
        }
        self.awaiting = false;
        true
    }
    pub fn accepts(&self, key: Key) -> bool {
        self.guard.accepts(key)
    }
    pub fn advance(&mut self, event: Advanced) -> bool {
        if !self.guard.advance(event) {
            return false;
        }
        self.key = Some(event.after);
        true
    }
    pub fn close(&mut self) {
        self.awaiting = false;
        self.key = None;
        self.guard.close();
    }
}
