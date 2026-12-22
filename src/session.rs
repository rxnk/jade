//! Client sessions: message queue, resuming and cleanup.

use std::{
    collections::{HashMap, VecDeque},
    sync::{Arc, Mutex, Weak},
    time::Duration,
};

use serde_json::{Value, json};
use tokio::sync::Notify;

use crate::{api::model::StateJson, lock, player::Player};

pub const QUEUE_LIMIT: usize = 256;

#[derive(Debug, Clone)]
pub enum Outgoing {
    Ready { resumed: bool, session_id: String },
    PlayerUpdate { guild_id: u64, state: StateJson },
    Stats(Value),
    Event(Value),
}

impl Outgoing {
    pub fn frame(&self) -> Value {
        let with_op = |op: &str, body: &Value| {
            let mut frame = json!({"op": op});
            if let (Some(frame), Some(body)) = (frame.as_object_mut(), body.as_object()) {
                frame.extend(body.clone());
            }
            frame
        };
        match self {
            Outgoing::Ready { resumed, session_id } => {
                json!({"op": "ready", "resumed": resumed, "sessionId": session_id})
            }
            Outgoing::PlayerUpdate { guild_id, state } => {
                json!({"op": "playerUpdate", "guildId": guild_id.to_string(), "state": state})
            }
            Outgoing::Stats(stats) => with_op("stats", stats),
            Outgoing::Event(event) => with_op("event", event),
        }
    }
}

type Map = Mutex<HashMap<String, Arc<Session>>>;

#[derive(Default)]
pub struct Sessions {
    map: Arc<Map>,
}

impl Sessions {
    pub fn new() -> Sessions {
        Sessions::default()
    }

    pub fn create(&self, user_id: u64) -> Arc<Session> {
        const ALPHABET: &[u8] = b"abcdefghijklmnopqrstuvwxyz0123456789";
        let id: String =
            rand::random::<[u8; 16]>().iter().map(|b| ALPHABET[*b as usize % ALPHABET.len()] as char).collect();
        let session = Arc::new(Session {
            id: id.clone(),
            user_id,
            map: Arc::downgrade(&self.map),
            wake: Notify::new(),
            inner: Mutex::new(Inner {
                queue: VecDeque::new(),
                socket: 0,
                attached: false,
                resuming: false,
                timeout: Duration::from_secs(60),
                closed: false,
                dropped: 0,
                players: HashMap::new(),
            }),
        });
        lock(&self.map).insert(id, session.clone());
        session
    }

    pub fn get(&self, id: &str) -> Option<Arc<Session>> {
        lock(&self.map).get(id).cloned()
    }

    /// All players, and those with a track.
    pub fn player_counts(&self) -> (usize, usize) {
        let sessions: Vec<Arc<Session>> = lock(&self.map).values().cloned().collect();
        let players: Vec<Arc<Player>> = sessions.iter().flat_map(|session| session.players()).collect();
        (players.len(), players.iter().filter(|player| player.is_playing()).count())
    }

    /// Average and highest voice ping in ms, `None` while nobody is connected.
    pub fn pings(&self) -> Option<(i64, i64)> {
        let sessions: Vec<Arc<Session>> = lock(&self.map).values().cloned().collect();
        let pings: Vec<i64> =
            sessions.iter().flat_map(|session| session.players()).filter_map(|player| player.ping()).collect();
        let highest = *pings.iter().max()?;
        Some((pings.iter().sum::<i64>() / pings.len() as i64, highest))
    }
}

pub struct Session {
    id: String,
    user_id: u64,
    map: Weak<Map>,
    wake: Notify,
    inner: Mutex<Inner>,
}

struct Inner {
    queue: VecDeque<Outgoing>,
    /// Goes up with every socket. Only the current one may read or detach.
    socket: u64,
    attached: bool,
    resuming: bool,
    timeout: Duration,
    closed: bool,
    dropped: u64,
    /// By guild id.
    players: HashMap<u64, Arc<Player>>,
}

impl Session {
    pub fn id(&self) -> &str {
        &self.id
    }

    pub fn user_id(&self) -> u64 {
        self.user_id
    }

    /// Never blocks. Dropped if there's no socket and no resume.
    pub fn send(&self, message: Outgoing) {
        let mut inner = lock(&self.inner);
        if inner.closed || !(inner.attached || inner.resuming) {
            return;
        }
        if inner.queue.len() >= QUEUE_LIMIT {
            // when full, drop an old playerUpdate first, those go stale anyway
            let oldest_update = inner.queue.iter().position(|m| matches!(m, Outgoing::PlayerUpdate { .. }));
            inner.queue.remove(oldest_update.unwrap_or(0));
            inner.dropped += 1;
            if inner.dropped % 100 == 1 {
                tracing::warn!(session = %self.id, dropped = inner.dropped, "client is not reading; dropping its oldest messages");
            }
        }
        inner.queue.push_back(message);
        drop(inner);
        self.wake.notify_waiters();
    }

    /// Returns this socket's number for `recv` and `detach`.
    pub fn attach(&self) -> u64 {
        let mut inner = lock(&self.inner);
        inner.socket += 1;
        inner.attached = true;
        let socket = inner.socket;
        drop(inner);
        self.wake.notify_waiters();
        socket
    }

    /// `None` once another socket took over or the session ended.
    pub async fn recv(&self, socket: u64) -> Option<Outgoing> {
        loop {
            let woken = self.wake.notified();
            tokio::pin!(woken);
            // register before looking, or a message in between gets missed
            woken.as_mut().enable();
            {
                let mut inner = lock(&self.inner);
                if inner.closed || inner.socket != socket {
                    return None;
                }
                if let Some(message) = inner.queue.pop_front() {
                    return Some(message);
                }
            }
            woken.await;
        }
    }

    /// Ends the session now, or after the timeout if it can resume.
    pub fn detach(self: &Arc<Self>, socket: u64) {
        let timeout = {
            let mut inner = lock(&self.inner);
            if inner.closed || inner.socket != socket {
                return;
            }
            inner.attached = false;
            inner.resuming.then_some(inner.timeout)
        };
        let Some(timeout) = timeout else {
            return self.close();
        };
        let session = self.clone();
        tokio::spawn(async move {
            tokio::time::sleep(timeout).await;
            let expired = {
                let inner = lock(&session.inner);
                !inner.attached && inner.socket == socket
            };
            if expired {
                tracing::info!(session = %session.id, "resume timeout passed; ending the session");
                session.close();
            }
        });
    }

    pub fn set_resuming(&self, resuming: bool, timeout: Duration) {
        let mut inner = lock(&self.inner);
        inner.resuming = resuming;
        inner.timeout = timeout;
    }

    pub fn resuming(&self) -> (bool, Duration) {
        let inner = lock(&self.inner);
        (inner.resuming, inner.timeout)
    }

    pub fn resumable(&self) -> bool {
        let inner = lock(&self.inner);
        inner.resuming && !inner.attached && !inner.closed
    }

    #[cfg(test)]
    pub fn is_closed(&self) -> bool {
        lock(&self.inner).closed
    }

    #[cfg(test)]
    pub fn queued(&self) -> usize {
        lock(&self.inner).queue.len()
    }

    #[cfg(test)]
    pub fn dropped(&self) -> u64 {
        lock(&self.inner).dropped
    }

    pub fn player(&self, guild_id: u64) -> Option<Arc<Player>> {
        lock(&self.inner).players.get(&guild_id).cloned()
    }

    pub fn players(&self) -> Vec<Arc<Player>> {
        lock(&self.inner).players.values().cloned().collect()
    }

    /// Gets or creates the guild's player. `None` once the session has ended, or nobody would ever
    /// clean it up.
    pub fn player_or(&self, guild_id: u64, make: impl FnOnce() -> Arc<Player>) -> Option<Arc<Player>> {
        let mut inner = lock(&self.inner);
        (!inner.closed).then(|| inner.players.entry(guild_id).or_insert_with(make).clone())
    }

    /// Only forgets it, the caller has to destroy it.
    pub fn remove_player(&self, guild_id: u64) -> Option<Arc<Player>> {
        lock(&self.inner).players.remove(&guild_id)
    }

    pub fn close(&self) {
        let players = {
            let mut inner = lock(&self.inner);
            if inner.closed {
                return;
            }
            inner.closed = true;
            inner.queue.clear();
            std::mem::take(&mut inner.players)
        };
        // outside the lock, because players send a last event to this session
        for player in players.values() {
            player.destroy();
        }
        if let Some(map) = self.map.upgrade() {
            lock(&map).remove(&self.id);
        }
        self.wake.notify_waiters();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        player::tests::{a_track, never},
        source::Sources,
    };
    use serde_json::json;

    fn update(guild: u64) -> Outgoing {
        Outgoing::PlayerUpdate {
            guild_id: guild,
            state: StateJson { time: 0, position: guild, connected: true, ping: 1 },
        }
    }

    fn event(n: u64) -> Outgoing {
        Outgoing::Event(json!({"type": "TrackStartEvent", "guildId": n.to_string()}))
    }

    #[tokio::test]
    async fn ids_are_16_lowercase_alphanumerics_and_unique() {
        let sessions = Sessions::new();
        let (a, b) = (sessions.create(1), sessions.create(1));
        assert_ne!(a.id(), b.id());
        assert_eq!(a.id().len(), 16);
        assert!(a.id().chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit()));
        assert!(sessions.get(a.id()).is_some() && sessions.get("nope").is_none());
    }

    #[tokio::test]
    async fn frames_have_lavalinks_shape() {
        let ready = Outgoing::Ready { resumed: false, session_id: "abc".into() };
        assert_eq!(ready.frame(), json!({"op": "ready", "resumed": false, "sessionId": "abc"}));
        assert_eq!(
            update(7).frame(),
            json!({"op": "playerUpdate", "guildId": "7", "state": {"time": 0, "position": 7, "connected": true, "ping": 1}})
        );
        assert_eq!(event(3).frame(), json!({"op": "event", "type": "TrackStartEvent", "guildId": "3"}));
        assert_eq!(Outgoing::Stats(json!({"players": 2})).frame(), json!({"op": "stats", "players": 2}));
    }

    #[tokio::test]
    async fn detach_without_resuming_ends_the_session() {
        let sessions = Sessions::new();
        let session = sessions.create(1);
        let socket = session.attach();
        session.detach(socket);
        assert!(sessions.get(session.id()).is_none());
        assert!(session.is_closed());
    }

    #[tokio::test(start_paused = true)]
    async fn detach_with_resuming_keeps_the_session_until_the_timeout() {
        let sessions = Sessions::new();
        let session = sessions.create(1);
        let socket = session.attach();
        session.set_resuming(true, Duration::from_secs(60));
        session.detach(socket);

        tokio::time::sleep(Duration::from_secs(59)).await;
        assert!(sessions.get(session.id()).is_some());
        tokio::time::sleep(Duration::from_secs(2)).await;
        assert!(sessions.get(session.id()).is_none());
    }

    #[tokio::test(start_paused = true)]
    async fn a_session_resumed_in_time_outlives_the_old_timeout() {
        let sessions = Sessions::new();
        let session = sessions.create(1);
        let first = session.attach();
        session.set_resuming(true, Duration::from_secs(60));
        session.detach(first);
        tokio::time::sleep(Duration::from_secs(30)).await;
        assert!(session.resumable());
        let second = session.attach();
        assert!(!session.resumable(), "an attached session cannot be taken over");

        tokio::time::sleep(Duration::from_secs(120)).await;
        assert!(sessions.get(session.id()).is_some());
        // a late close of the first socket must not end the session
        session.detach(first);
        assert!(sessions.get(session.id()).is_some());
        assert!(session.recv(first).await.is_none());
        session.send(event(1));
        assert_eq!(session.recv(second).await.unwrap().frame()["guildId"], "1");
    }

    #[tokio::test]
    async fn messages_sent_while_detached_and_resuming_arrive_in_order() {
        let sessions = Sessions::new();
        let session = sessions.create(1);
        let socket = session.attach();
        session.set_resuming(true, Duration::from_secs(60));
        session.detach(socket);
        for n in 0..5 {
            session.send(event(n));
        }
        let socket = session.attach();
        for n in 0..5 {
            assert_eq!(session.recv(socket).await.unwrap().frame()["guildId"], n.to_string());
        }
    }

    #[tokio::test]
    async fn the_queue_is_bounded_and_drops_player_updates_first() {
        let sessions = Sessions::new();
        let session = sessions.create(1);
        let socket = session.attach();
        session.set_resuming(true, Duration::from_secs(60));
        session.detach(socket);

        for n in 0..100 {
            session.send(update(n));
        }
        for n in 0..200 {
            session.send(event(n));
        }
        assert_eq!(session.queued(), QUEUE_LIMIT);
        assert_eq!(session.dropped(), 44);
        // 44 updates were dropped, but no events
        let socket = session.attach();
        let mut events = Vec::new();
        for _ in 0..QUEUE_LIMIT {
            let frame = session.recv(socket).await.unwrap().frame();
            if frame["op"] == "event" {
                events.push(frame["guildId"].as_str().unwrap().parse::<u64>().unwrap());
            }
        }
        assert_eq!(events, (0..200).collect::<Vec<_>>());

        // with only events left, the oldest goes
        session.detach(socket);
        for n in 0..300 {
            session.send(event(n));
        }
        assert_eq!(session.queued(), QUEUE_LIMIT);
        let socket = session.attach();
        assert_eq!(session.recv(socket).await.unwrap().frame()["guildId"], "44");
    }

    #[tokio::test]
    async fn recv_waits_for_a_message() {
        let sessions = Sessions::new();
        let session = sessions.create(1);
        let socket = session.attach();
        let waiting = tokio::spawn({
            let session = session.clone();
            async move { session.recv(socket).await }
        });
        tokio::task::yield_now().await;
        session.send(event(9));
        assert_eq!(waiting.await.unwrap().unwrap().frame()["guildId"], "9");
    }

    fn a_player(session: &Arc<Session>, guild: u64) -> Arc<Player> {
        let sources = Arc::new(Sources::new(vec![Arc::new(never(""))]));
        let make = || Player::new(guild, 1, sources, session.clone(), Duration::from_secs(3600));
        session.player_or(guild, make).unwrap()
    }

    #[tokio::test]
    async fn a_session_keeps_one_player_for_each_guild() {
        let session = Sessions::new().create(1);
        let player = a_player(&session, 7);
        assert!(Arc::ptr_eq(&a_player(&session, 7), &player));
        a_player(&session, 8);

        assert!(Arc::ptr_eq(&session.player(7).unwrap(), &player));
        assert!(session.player(9).is_none());
        assert_eq!(session.players().len(), 2);
        assert!(Arc::ptr_eq(&session.remove_player(7).unwrap(), &player));
        assert!(session.player(7).is_none() && session.remove_player(7).is_none());
    }

    #[tokio::test]
    async fn closing_a_session_destroys_its_players() {
        let session = Sessions::new().create(1);
        let player = a_player(&session, 7);
        player.play(a_track(), json!({}), false);
        session.close();

        assert_eq!(player.snapshot().track, None);
        player.play(a_track(), json!({}), false);
        assert_eq!(player.snapshot().track, None);
        assert_eq!(session.players().len(), 0);
        // a request that was still in flight
        let late = || Player::new(8, 1, Arc::new(Sources::new(vec![])), session.clone(), Duration::from_secs(1));
        assert!(session.player_or(8, late).is_none());
    }

    #[tokio::test]
    async fn players_are_counted_across_sessions() {
        let sessions = Sessions::new();
        let (a, b) = (sessions.create(1), sessions.create(2));
        assert_eq!(sessions.player_counts(), (0, 0));
        a_player(&a, 7).play(a_track(), json!({}), false);
        a_player(&a, 8);
        a_player(&b, 7).play(a_track(), json!({}), false);
        assert_eq!(sessions.player_counts(), (3, 2));
    }
}
