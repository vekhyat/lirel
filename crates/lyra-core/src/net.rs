//! What Lyra's HTTP clients tell each other about dead connections.
//!
//! A connection kept open for the next request can die without either end hearing of it: Wi-Fi
//! reconnects, a laptop sleeps, a phone hotspot forgets its connections. The next request on it
//! waits for an answer that never comes. They all die together, so once one is found dead or the
//! network link went down, every client opens new connections instead of trying its old ones.
//!
//! [`ask`] sends a request that way, and [`ask_catalog`] does the same for catalog requests
//! that may take a little longer to answer on a recently used connection. Both need an agent
//! built with [`connector`].

use std::cell::{Cell, RefCell};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, mpsc};
use std::time::{Duration, Instant};

use ureq::unversioned::transport::{
    Buffers, ConnectionDetails, Connector, DefaultConnector, NextTimeout, Transport,
};

/// How long a request on a kept connection may go unanswered before it is sent again on a new one.
pub const FIRST_ANSWER: Duration = Duration::from_secs(2);

/// How long a recently used kept connection may leave an idempotent catalog request unanswered.
/// A healthy warm catalog response can take slightly more than [`FIRST_ANSWER`].
const CATALOG_FIRST_ANSWER: Duration = Duration::from_secs(6);

/// A kept connection is only given [`CATALOG_FIRST_ANSWER`] when it was used this recently.
/// Older connections are replaced instead of risking a long wait on a stale socket.
const CATALOG_RECENT: Duration = Duration::from_secs(2);

static STATE: Mutex<State> = Mutex::new(State {
    last_dead: None,
    links: None,
    links_at: None,
});

/// Reading every adapter's `/sys` counter on each request is unnecessary; checking at most
/// once per second bounds the work during bursts of requests.
const LINK_CHECK_INTERVAL: Duration = Duration::from_secs(1);

struct State {
    last_dead: Option<Instant>,
    /// [`link_changes`] when a request last asked.
    links: Option<u64>,
    /// When `links` was last read from `/sys`.
    links_at: Option<Instant>,
}

impl State {
    #[cfg(test)]
    fn usable_idle_age(&mut self, most: Duration, links: u64) -> Duration {
        self.apply_links(most, links, Instant::now())
    }

    fn apply_links(&mut self, most: Duration, links: u64, now: Instant) -> Duration {
        if self.links.replace(links).is_some_and(|seen| seen != links) {
            self.last_dead = Some(now);
        }
        self.last_dead
            .map_or(most, |at| now.saturating_duration_since(at).min(most))
    }

    /// Reads the link counter through `read_links` at most once per [`LINK_CHECK_INTERVAL`].
    fn link_usable_idle_age(
        &mut self,
        most: Duration,
        now: Instant,
        mut read_links: impl FnMut() -> u64,
    ) -> Duration {
        let due = self
            .links_at
            .is_none_or(|at| now.saturating_duration_since(at) >= LINK_CHECK_INTERVAL);
        let links = if due {
            let links = read_links();
            self.links_at = Some(now);
            links
        } else {
            self.links.unwrap_or(0)
        };
        self.apply_links(most, links, now)
    }
}

fn state() -> MutexGuard<'static, State> {
    STATE.lock().unwrap_or_else(|e| e.into_inner())
}

/// How often this computer's network adapters went up or down since it started. Always 0 where
/// the system doesn't say. Virtual links (containers, VPNs) come and go without the network
/// failing, and have no `device`.
fn link_changes() -> u64 {
    std::fs::read_dir("/sys/class/net")
        .into_iter()
        .flatten()
        .flatten()
        .filter(|link| link.path().join("device").exists())
        .filter_map(|link| std::fs::read_to_string(link.path().join("carrier_changes")).ok())
        .filter_map(|count| count.trim().parse::<u64>().ok())
        .sum()
}

/// A connection stopped answering.
pub fn found_dead() {
    state().last_dead = Some(Instant::now());
}

/// How long ago a kept connection may last have been used: up to `most`, but only since the
/// network last failed.
fn usable_idle_age(most: Duration) -> Duration {
    let mut state = state();
    state.link_usable_idle_age(most, Instant::now(), link_changes)
}

thread_local! {
    /// The repeatable request this thread is sending.
    static ASKING: Cell<Option<Asking>> = const { Cell::new(None) };
    /// The longest silence this thread accepts while it reads a body.
    static SILENCE: Cell<Option<Duration>> = const { Cell::new(None) };
    /// Set when a catalog request actually starts on a reused kept connection.
    static REUSE_SIGNAL: RefCell<Option<Arc<AtomicBool>>> = const { RefCell::new(None) };
}

/// Tells the catalog hedge whether the request really started on a kept connection.
struct ReuseSignalGuard(Option<Arc<AtomicBool>>);

impl ReuseSignalGuard {
    fn set(flag: Arc<AtomicBool>) -> Self {
        let previous = REUSE_SIGNAL.with(|slot| slot.borrow_mut().replace(flag));
        Self(previous)
    }
}

impl Drop for ReuseSignalGuard {
    fn drop(&mut self) {
        let previous = self.0.take();
        REUSE_SIGNAL.with(|slot| *slot.borrow_mut() = previous);
    }
}

fn mark_connection_reused() {
    REUSE_SIGNAL.with(|slot| {
        if let Some(flag) = slot.borrow().as_ref() {
            flag.store(true, Ordering::Release);
        }
    });
}

#[derive(Clone, Copy)]
struct Asking {
    /// How long ago its connection may last have been used.
    most_idle: Duration,
    /// How long a kept connection may leave it unanswered.
    answer_within: Duration,
}

/// Runs `run` with `key` set to `value` on this thread.
fn with<V: Copy, T>(
    key: &'static std::thread::LocalKey<Cell<V>>,
    value: V,
    run: impl FnOnce() -> T,
) -> T {
    struct Reset<V: Copy + 'static>(&'static std::thread::LocalKey<Cell<V>>, V);
    impl<V: Copy> Drop for Reset<V> {
        fn drop(&mut self) {
            self.0.set(self.1);
        }
    }
    let _reset = Reset(key, key.replace(value));
    run()
}

/// Sends a request that is safe to repeat, on a connection used within `most_idle` if there is
/// one. If that one turns out dead, sends it once more on a new connection. A new connection
/// keeps the agent's own time limits, so a slow network is never mistaken for a dead one.
///
/// Nothing here goes through ureq's request-level configuration: a request that has one makes
/// ureq build its TLS setup again for every connection.
pub fn ask<T>(
    most_idle: Duration,
    send: impl FnMut() -> Result<T, ureq::Error>,
) -> Result<T, ureq::Error> {
    ask_within(FIRST_ANSWER, most_idle, send)
}

/// Sends an idempotent catalog request that may wait longer for a slow answer, but only on a
/// connection used within the last [`CATALOG_RECENT`]. Older kept connections are replaced
/// instead of being given the longer wait. Like [`ask`], a dead kept connection is retried once
/// on a new connection; a new connection keeps the agent's own time limits.
///
/// A kept connection that was already closed is rejected when it is reused, and one closed while
/// a request is waiting is retried as soon as the close is read. If a reused kept connection has
/// still not answered after [`FIRST_ANSWER`], a second request starts in parallel on a fresh
/// connection without aborting the first; whichever succeeds first is returned. The losing
/// request's response is dropped without touching session or token state.
pub fn ask_catalog<T, F>(most_idle: Duration, send: F) -> Result<T, ureq::Error>
where
    T: Send + 'static,
    F: Fn() -> Result<T, ureq::Error> + Send + Sync + 'static,
{
    ask_catalog_within(CATALOG_FIRST_ANSWER, CATALOG_RECENT, most_idle, send)
}

fn ask_catalog_within<T, F>(
    answer_within: Duration,
    recent: Duration,
    most_idle: Duration,
    send: F,
) -> Result<T, ureq::Error>
where
    T: Send + 'static,
    F: Fn() -> Result<T, ureq::Error> + Send + Sync + 'static,
{
    ask_catalog_hedged(answer_within, recent, most_idle, FIRST_ANSWER, send)
}

fn ask_catalog_hedged<T, F>(
    answer_within: Duration,
    recent: Duration,
    most_idle: Duration,
    hedge_after: Duration,
    send: F,
) -> Result<T, ureq::Error>
where
    T: Send + 'static,
    F: Fn() -> Result<T, ureq::Error> + Send + Sync + 'static,
{
    let send = Arc::new(send);
    let result = catalog_attempt(
        answer_within,
        most_idle.min(recent),
        hedge_after,
        Arc::clone(&send),
    );
    match result {
        Err(err) if is_dead(&err) => with(
            &ASKING,
            Some(Asking {
                most_idle: Duration::ZERO,
                answer_within,
            }),
            || send.as_ref()(),
        ),
        result => result,
    }
}

fn catalog_attempt<T, F>(
    answer_within: Duration,
    most_idle: Duration,
    hedge_after: Duration,
    send: Arc<F>,
) -> Result<T, ureq::Error>
where
    T: Send + 'static,
    F: Fn() -> Result<T, ureq::Error> + Send + Sync + 'static,
{
    let (tx, rx) = mpsc::channel();
    let reused = Arc::new(AtomicBool::new(false));
    let reused_orig = Arc::clone(&reused);
    let send_orig = Arc::clone(&send);
    let tx_orig = tx.clone();
    let spawned = std::thread::Builder::new()
        .name("catalog request".into())
        .spawn(move || {
            let result = with(
                &ASKING,
                Some(Asking {
                    most_idle,
                    answer_within,
                }),
                || {
                    let _reuse = ReuseSignalGuard::set(reused_orig);
                    send_orig.as_ref()()
                },
            );
            let _ = tx_orig.send((false, result));
        });
    if spawned.is_err() {
        return with(
            &ASKING,
            Some(Asking {
                most_idle,
                answer_within,
            }),
            || send.as_ref()(),
        );
    }

    let mut hedge_started = false;
    let mut original_done = false;
    let mut hedge_error: Option<ureq::Error> = None;
    loop {
        if !hedge_started {
            match rx.recv_timeout(hedge_after) {
                Ok((_, result)) => return result,
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    if !reused.load(Ordering::Acquire) {
                        return receive_result(&rx);
                    }
                    hedge_started = true;
                    let send_hedge = Arc::clone(&send);
                    let tx_hedge = tx.clone();
                    let spawned = std::thread::Builder::new()
                        .name("catalog hedge".into())
                        .spawn(move || {
                            let result = with(
                                &ASKING,
                                Some(Asking {
                                    most_idle: Duration::ZERO,
                                    answer_within,
                                }),
                                || send_hedge.as_ref()(),
                            );
                            let _ = tx_hedge.send((true, result));
                        });
                    if spawned.is_err() {
                        return receive_result(&rx);
                    }
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => return Err(worker_stopped()),
            }
        } else {
            match rx.recv() {
                Ok((is_hedge, result)) => match (is_hedge, result) {
                    (_, Ok(value)) => return Ok(value),
                    (true, Err(err)) => {
                        if original_done {
                            return Err(err);
                        }
                        hedge_error = Some(err);
                    }
                    (false, Err(err)) => {
                        if !is_dead(&err) {
                            return Err(err);
                        }
                        original_done = true;
                        if let Some(hedge_err) = hedge_error.take() {
                            return Err(hedge_err);
                        }
                        // The hedge is the fresh retry; wait for its answer.
                    }
                },
                Err(_) => {
                    return match hedge_error.take() {
                        Some(err) => Err(err),
                        None => Err(worker_stopped()),
                    };
                }
            }
        }
    }
}

fn receive_result<T>(
    rx: &mpsc::Receiver<(bool, Result<T, ureq::Error>)>,
) -> Result<T, ureq::Error> {
    rx.recv()
        .map_or_else(|_| Err(worker_stopped()), |(_, result)| result)
}

fn worker_stopped() -> ureq::Error {
    ureq::Error::Io(std::io::Error::other("catalog request worker stopped"))
}

fn is_dead(err: &ureq::Error) -> bool {
    matches!(err, ureq::Error::Io(e) if e.get_ref().is_some_and(|e| e.is::<Dead>()))
}

fn ask_within<T>(
    answer_within: Duration,
    most_idle: Duration,
    mut send: impl FnMut() -> Result<T, ureq::Error>,
) -> Result<T, ureq::Error> {
    let asking = |most_idle| {
        Some(Asking {
            most_idle,
            answer_within,
        })
    };
    match with(&ASKING, asking(most_idle), &mut send) {
        Err(err) if is_dead(&err) => with(&ASKING, asking(Duration::ZERO), send),
        result => result,
    }
}

/// Reads part of a body whose connection rested, for example during a pause, and may have died
/// meanwhile: silence longer than `silence` is an error.
pub fn read_rested<T>(silence: Duration, read: impl FnOnce() -> T) -> T {
    with(&SILENCE, Some(silence), read)
}

/// A kept connection closed, failed or stayed silent before answering.
#[derive(Debug, thiserror::Error)]
#[error("the kept connection was dead")]
struct Dead;

fn dead() -> ureq::Error {
    ureq::Error::Io(std::io::Error::other(Dead))
}

/// ureq's own connector, with connections that know when they are being reused.
pub fn connector() -> impl Connector {
    DefaultConnector::new().chain(Watch)
}

#[derive(Debug)]
struct Watch;

impl<In: Transport> Connector<In> for Watch {
    type Out = Watched<In>;

    fn connect(
        &self,
        _: &ConnectionDetails,
        chained: Option<In>,
    ) -> Result<Option<Self::Out>, ureq::Error> {
        Ok(chained.map(|inner| Watched {
            inner,
            kept: None,
            asked: None,
        }))
    }
}

#[derive(Debug)]
struct Watched<T> {
    inner: T,
    /// When it was returned to the pool, if nothing was received since.
    kept: Option<Instant>,
    /// When the request now waiting on a kept connection was sent.
    asked: Option<Instant>,
}

impl<T: Transport> Watched<T> {
    /// Runs one step of a request. On a kept connection that has yet to answer, only for what is
    /// left of [`Asking::answer_within`].
    fn step<R>(
        &mut self,
        mut timeout: NextTimeout,
        run: impl FnOnce(&mut T, NextTimeout) -> Result<R, ureq::Error>,
    ) -> Result<R, ureq::Error> {
        let Some(asking) = ASKING.get().filter(|_| self.kept.is_some()) else {
            return run(&mut self.inner, timeout);
        };
        mark_connection_reused();
        let asked = *self.asked.get_or_insert_with(Instant::now);
        let left = asking.answer_within.saturating_sub(asked.elapsed());
        if left.is_zero() {
            found_dead();
            return Err(dead());
        }
        let own_limit = *timeout.after <= left;
        if !own_limit {
            timeout.after = left.into();
        }
        match run(&mut self.inner, timeout) {
            Err(e @ ureq::Error::Timeout(_)) if own_limit => Err(e),
            Err(ureq::Error::Io(_) | ureq::Error::Timeout(_)) => {
                found_dead();
                Err(dead())
            }
            result => result,
        }
    }
}

impl<T: Transport> Transport for Watched<T> {
    fn buffers(&mut self) -> &mut dyn Buffers {
        self.inner.buffers()
    }

    fn transmit_output(&mut self, amount: usize, timeout: NextTimeout) -> Result<(), ureq::Error> {
        self.step(timeout, |inner, timeout| {
            inner.transmit_output(amount, timeout)
        })
    }

    fn await_input(&mut self, timeout: NextTimeout) -> Result<bool, ureq::Error> {
        if self.kept.is_none()
            && let Some(silence) = SILENCE.get()
        {
            let mut timeout = timeout.for_read();
            let shorter = silence < *timeout.after;
            if shorter {
                timeout.after = silence.into();
                timeout.reason = ureq::Timeout::PerRead;
                timeout.per_read = None;
            }
            let got = self.inner.await_input(timeout);
            if shorter && matches!(got, Err(ureq::Error::Timeout(_))) {
                found_dead();
            }
            return got;
        }
        let got = self.step(timeout, |inner, timeout| inner.await_input(timeout))?;
        // Closed while it was idle. That happens on a working network too, but the other kept
        // connections are likely old enough to be dead as well.
        if !got && self.kept.is_some() && ASKING.get().is_some() {
            found_dead();
            return Err(dead());
        }
        self.kept = None;
        self.asked = None;
        Ok(got)
    }

    /// ureq asks this when a response is finished, before it keeps the connection, and again
    /// before it uses the connection for another request.
    fn is_open(&mut self) -> bool {
        let reused = self.kept.is_some();
        self.asked = None;
        if let Some(since) = self.kept {
            let most = ASKING.get().map_or(Duration::MAX, |a| a.most_idle);
            if since.elapsed() >= usable_idle_age(most) {
                return false;
            }
        } else {
            self.kept = Some(Instant::now());
        }
        let open = self.inner.is_open();
        if !open && reused {
            found_dead();
        }
        open
    }

    fn is_tls(&self) -> bool {
        self.inner.is_tls()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader, Write};
    use std::net::{TcpListener, TcpStream};
    use std::sync::mpsc;

    /// Short enough for a test, long enough for a busy machine.
    const LIMIT: Duration = Duration::from_millis(300);
    const BENCH_MAX_IDLE: Duration = Duration::from_secs(60);
    const BENCH_WARM_DELAY: Duration = Duration::from_millis(2300);

    fn read_request(socket: &TcpStream) -> bool {
        let mut lines = BufReader::new(socket.try_clone().unwrap()).lines();
        loop {
            match lines.next() {
                Some(Ok(line)) if line.is_empty() => return true,
                Some(Ok(_)) => {}
                _ => return false,
            }
        }
    }

    fn answer(mut socket: &TcpStream) {
        socket
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok")
            .unwrap();
    }

    fn answer_body(mut socket: &TcpStream, body: &str) {
        write!(
            socket,
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        )
        .unwrap();
    }

    /// Runs `serve` on the connections made to the returned URL.
    fn server(serve: impl FnOnce(TcpListener) + Send + 'static) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/", listener.local_addr().unwrap());
        std::thread::spawn(move || serve(listener));
        url
    }

    fn agent() -> ureq::Agent {
        ureq::Agent::with_parts(
            ureq::Agent::config_builder()
                .timeout_recv_response(Some(Duration::from_secs(5)))
                .build(),
            connector(),
            ureq::unversioned::resolver::DefaultResolver::default(),
        )
    }

    /// What one test finds dead rules out the connections of the others.
    fn alone() -> MutexGuard<'static, ()> {
        static ALONE: Mutex<()> = Mutex::new(());
        ALONE.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Forget pooled connections from a previous measurement.
    fn reset_shared_state() {
        let mut state = state();
        *state = State {
            last_dead: None,
            links: None,
            links_at: None,
        };
    }

    /// The body, and how many times the request was sent.
    fn get(agent: &ureq::Agent, url: &str) -> (Result<String, ureq::Error>, usize) {
        let mut sent = 0;
        let body = ask_within(LIMIT, MOST, || {
            sent += 1;
            agent.get(url).call()
        })
        .and_then(|mut response| response.body_mut().read_to_string());
        (body, sent)
    }

    /// The body, and how many times a catalog request was sent.
    fn get_catalog_within(
        agent: &ureq::Agent,
        url: &str,
        answer_within: Duration,
        recent: Duration,
    ) -> (Result<String, ureq::Error>, usize) {
        get_catalog_hedged(agent, url, answer_within, recent, FIRST_ANSWER)
    }

    fn get_catalog_hedged(
        agent: &ureq::Agent,
        url: &str,
        answer_within: Duration,
        recent: Duration,
        hedge_after: Duration,
    ) -> (Result<String, ureq::Error>, usize) {
        let sent = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let sent_bg = Arc::clone(&sent);
        let agent = agent.clone();
        let url = url.to_string();
        let body = ask_catalog_hedged(answer_within, recent, MOST, hedge_after, move || {
            sent_bg.fetch_add(1, Ordering::SeqCst);
            agent.get(&url).call()
        })
        .and_then(|mut response| response.body_mut().read_to_string());
        (body, sent.load(Ordering::SeqCst))
    }

    #[test]
    fn a_dead_kept_connection_costs_one_short_wait() {
        let _alone = alone();
        let url = server(|listener| {
            let mut open = Vec::new();
            // Answers only the first request on each connection.
            while let Ok((socket, _)) = listener.accept() {
                read_request(&socket);
                answer(&socket);
                open.push(socket);
            }
        });
        let agent = agent();
        assert_eq!(get(&agent, &url).0.unwrap(), "ok");
        let began = Instant::now();
        let (body, sent) = get(&agent, &url);
        let took = began.elapsed();
        assert_eq!((body.unwrap().as_str(), sent), ("ok", 2));
        assert!(took >= LIMIT && took < LIMIT * 5, "waited {took:?}");
    }

    #[test]
    fn a_slow_answer_on_a_new_connection_is_waited_for() {
        let _alone = alone();
        let url = server(|listener| {
            let (socket, _) = listener.accept().unwrap();
            read_request(&socket);
            std::thread::sleep(LIMIT * 3);
            answer(&socket);
        });
        let (body, sent) = get(&agent(), &url);
        assert_eq!((body.unwrap().as_str(), sent), ("ok", 1));
    }

    #[test]
    fn a_slow_server_gets_the_full_time_after_one_repeat() {
        let _alone = alone();
        let url = server(|listener| {
            let mut open = Vec::new();
            for wait in [Duration::ZERO, LIMIT * 3] {
                let (socket, _) = listener.accept().unwrap();
                read_request(&socket);
                std::thread::sleep(wait);
                answer(&socket);
                open.push(socket);
            }
        });
        let agent = agent();
        assert_eq!(get(&agent, &url).0.unwrap(), "ok");
        let (body, sent) = get(&agent, &url);
        assert_eq!((body.unwrap().as_str(), sent), ("ok", 2));
    }

    #[test]
    fn a_slow_catalog_answer_on_a_recent_kept_connection_is_not_repeated() {
        let _alone = alone();
        let recent = Duration::from_millis(300);
        let answer_within = Duration::from_millis(1200);
        let delay = Duration::from_millis(600);
        let url = server(move |listener| {
            let (socket, _) = listener.accept().unwrap();
            read_request(&socket);
            answer(&socket);
            read_request(&socket);
            std::thread::sleep(delay);
            answer(&socket);
        });
        let agent = agent();
        assert_eq!(
            get_catalog_within(&agent, &url, answer_within, recent)
                .0
                .unwrap(),
            "ok"
        );
        let began = Instant::now();
        let (body, sent) = get_catalog_within(&agent, &url, answer_within, recent);
        let took = began.elapsed();
        assert_eq!((body.unwrap().as_str(), sent), ("ok", 1));
        assert!(took >= delay && took < answer_within, "waited {took:?}");
    }

    #[test]
    fn a_stale_catalog_connection_is_replaced_before_it_can_stall() {
        let _alone = alone();
        let recent = Duration::from_millis(300);
        let answer_within = Duration::from_millis(1200);
        let (seen, connections) = mpsc::channel();
        let url = server(move |listener| {
            while let Ok((socket, _)) = listener.accept() {
                let _ = seen.send(());
                std::thread::spawn(move || {
                    if !read_request(&socket) {
                        return;
                    }
                    answer(&socket);
                    if read_request(&socket) {
                        std::thread::sleep(Duration::from_secs(5));
                    }
                });
            }
        });
        let agent = agent();
        assert_eq!(
            get_catalog_within(&agent, &url, answer_within, recent)
                .0
                .unwrap(),
            "ok"
        );
        std::thread::sleep(recent + Duration::from_millis(100));
        let began = Instant::now();
        let (body, sent) = get_catalog_within(&agent, &url, answer_within, recent);
        let took = began.elapsed();
        assert_eq!((body.unwrap().as_str(), sent), ("ok", 1));
        assert!(took < LIMIT, "waited {took:?} on a stale connection");
        assert_eq!(connections.try_iter().count(), 2);
    }

    #[test]
    fn a_closed_kept_connection_is_replaced_without_waiting() {
        let _alone = alone();
        let (seen, connections) = mpsc::channel();
        let url = server(move |listener| {
            while let Ok((socket, _)) = listener.accept() {
                let _ = seen.send(());
                read_request(&socket);
                answer(&socket);
            }
        });
        let agent = agent();
        assert_eq!(get(&agent, &url).0.unwrap(), "ok");
        std::thread::sleep(Duration::from_millis(50));
        let began = Instant::now();
        let (body, sent) = get(&agent, &url);
        let took = began.elapsed();
        assert_eq!(body.unwrap(), "ok");
        assert!(sent <= 2);
        assert!(took < LIMIT, "waited {took:?} on a closed connection");
        assert_eq!(connections.try_iter().count(), 2);
    }

    #[test]
    fn a_dead_recent_catalog_connection_is_retried_once() {
        let _alone = alone();
        let recent = Duration::from_millis(300);
        let answer_within = Duration::from_millis(900);
        let url = server(move |listener| {
            let (first, _) = listener.accept().unwrap();
            std::thread::spawn(move || {
                if !read_request(&first) {
                    return;
                }
                answer(&first);
                if read_request(&first) {
                    std::thread::sleep(Duration::from_secs(5));
                }
            });
            if let Ok((second, _)) = listener.accept()
                && read_request(&second)
            {
                answer(&second);
            }
        });
        let agent = agent();
        assert_eq!(
            get_catalog_within(&agent, &url, answer_within, recent)
                .0
                .unwrap(),
            "ok"
        );
        let began = Instant::now();
        let (body, sent) = get_catalog_within(&agent, &url, answer_within, recent);
        let took = began.elapsed();
        assert_eq!((body.unwrap().as_str(), sent), ("ok", 2));
        assert!(
            took >= answer_within && took < answer_within * 4,
            "waited {took:?}"
        );
    }

    #[test]
    fn a_recent_dead_catalog_connection_is_retried_once_after_the_limit() {
        let _alone = alone();
        reset_shared_state();
        let recent = Duration::from_millis(500);
        let answer_within = Duration::from_millis(900);
        let (seen, connections) = mpsc::channel();
        let url = server(move |listener| {
            let (first, _) = listener.accept().unwrap();
            let _ = seen.send(());
            std::thread::spawn(move || {
                if !read_request(&first) {
                    return;
                }
                answer(&first);
                if read_request(&first) {
                    // Keep the socket open but never answer the reused request.
                    std::thread::sleep(Duration::from_secs(5));
                }
            });
            if let Ok((second, _)) = listener.accept() {
                let _ = seen.send(());
                if read_request(&second) {
                    answer(&second);
                }
            }
        });
        let agent = agent();
        assert_eq!(
            get_catalog_within(&agent, &url, answer_within, recent)
                .0
                .unwrap(),
            "ok"
        );
        assert_eq!(connections.try_iter().count(), 1);
        // Still inside the recent window, so the kept connection is reused.
        std::thread::sleep(recent / 2);
        let began = Instant::now();
        let (body, sent) = get_catalog_within(&agent, &url, answer_within, recent);
        let took = began.elapsed();
        assert_eq!((body.unwrap().as_str(), sent), ("ok", 2));
        assert!(
            took >= answer_within && took < answer_within * 3,
            "waited {took:?} on a recent dead connection"
        );
        assert_eq!(connections.try_iter().count(), 1);
    }

    #[test]
    fn a_recent_dead_catalog_connection_is_hedged_after_first_answer() {
        let _alone = alone();
        reset_shared_state();
        let recent = Duration::from_millis(600);
        let answer_within = Duration::from_millis(900);
        let hedge_after = Duration::from_millis(250);
        let (seen, connections) = mpsc::channel();
        let url = server(move |listener| {
            let (first, _) = listener.accept().unwrap();
            let _ = seen.send(());
            std::thread::spawn(move || {
                if !read_request(&first) {
                    return;
                }
                answer(&first);
                if read_request(&first) {
                    std::thread::sleep(Duration::from_secs(5));
                }
            });
            if let Ok((second, _)) = listener.accept() {
                let _ = seen.send(());
                if read_request(&second) {
                    answer(&second);
                }
            }
        });
        let agent = agent();
        assert_eq!(
            get_catalog_hedged(&agent, &url, answer_within, recent, hedge_after)
                .0
                .unwrap(),
            "ok"
        );
        assert_eq!(connections.try_iter().count(), 1);
        std::thread::sleep(recent / 2);
        let began = Instant::now();
        let (body, sent) = get_catalog_hedged(&agent, &url, answer_within, recent, hedge_after);
        let took = began.elapsed();
        assert_eq!((body.unwrap().as_str(), sent), ("ok", 2));
        assert!(
            took >= hedge_after && took < answer_within,
            "hedge waited {took:?} for a dead recent connection"
        );
        assert_eq!(connections.try_iter().count(), 1);
        // Let the detached original worker reach its limit before the next test.
        std::thread::sleep(answer_within.saturating_sub(took) + Duration::from_millis(100));
        reset_shared_state();
    }

    #[test]
    fn a_healthy_slow_answer_on_a_recent_connection_wins_over_a_slower_hedge() {
        let _alone = alone();
        reset_shared_state();
        let recent = Duration::from_millis(800);
        let answer_within = Duration::from_millis(1000);
        let hedge_after = Duration::from_millis(150);
        let url = server(move |listener| {
            let (first, _) = listener.accept().unwrap();
            if !read_request(&first) {
                return;
            }
            answer_body(&first, "original");
            std::thread::spawn(move || {
                if read_request(&first) {
                    std::thread::sleep(Duration::from_millis(350));
                    answer_body(&first, "original");
                }
            });
            if let Ok((second, _)) = listener.accept() {
                if read_request(&second) {
                    std::thread::sleep(Duration::from_millis(650));
                    answer_body(&second, "hedge");
                }
            }
        });
        let agent = agent();
        assert_eq!(
            get_catalog_hedged(&agent, &url, answer_within, recent, hedge_after)
                .0
                .unwrap(),
            "original"
        );
        let began = Instant::now();
        let (body, sent) = get_catalog_hedged(&agent, &url, answer_within, recent, hedge_after);
        let took = began.elapsed();
        assert_eq!((body.unwrap().as_str(), sent), ("original", 2));
        assert!(
            took >= Duration::from_millis(350) && took < Duration::from_millis(700),
            "wait {took:?}"
        );
        std::thread::sleep(Duration::from_millis(500));
        reset_shared_state();
    }

    #[test]
    fn a_slow_fresh_catalog_connection_does_not_start_a_hedge() {
        let _alone = alone();
        reset_shared_state();
        let recent = Duration::from_millis(800);
        let answer_within = Duration::from_millis(900);
        let hedge_after = Duration::from_millis(150);
        let url = server(move |listener| {
            let (socket, _) = listener.accept().unwrap();
            if read_request(&socket) {
                std::thread::sleep(Duration::from_millis(400));
                answer(&socket);
            }
        });
        let began = Instant::now();
        let (body, sent) = get_catalog_hedged(&agent(), &url, answer_within, recent, hedge_after);
        let took = began.elapsed();
        assert_eq!((body.unwrap().as_str(), sent), ("ok", 1));
        assert!(took >= Duration::from_millis(400), "waited {took:?}");
        reset_shared_state();
    }

    #[test]
    fn a_recent_catalog_connection_closed_while_waiting_is_retried_without_the_limit() {
        let _alone = alone();
        reset_shared_state();
        let recent = Duration::from_secs(2);
        let answer_within = Duration::from_secs(2);
        let (seen, connections) = mpsc::channel();
        let url = server(move |listener| {
            let (first, _) = listener.accept().unwrap();
            let _ = seen.send(());
            std::thread::spawn(move || {
                if !read_request(&first) {
                    return;
                }
                answer(&first);
                // Closing after the reused request is read wakes the reader without waiting.
                let _ = read_request(&first);
            });
            if let Ok((second, _)) = listener.accept() {
                let _ = seen.send(());
                if read_request(&second) {
                    answer(&second);
                }
            }
        });
        let agent = agent();
        assert_eq!(
            get_catalog_within(&agent, &url, answer_within, recent)
                .0
                .unwrap(),
            "ok"
        );
        assert_eq!(connections.try_iter().count(), 1);
        let began = Instant::now();
        let (body, sent) = get_catalog_within(&agent, &url, answer_within, recent);
        let took = began.elapsed();
        assert_eq!((body.unwrap().as_str(), sent), ("ok", 2));
        assert!(
            took < answer_within / 2,
            "waited {took:?} on a recently closed connection"
        );
        assert_eq!(connections.try_iter().count(), 1);
    }

    #[test]
    fn a_connection_idle_for_too_long_is_replaced() {
        let _alone = alone();
        let (seen, connections) = mpsc::channel();
        let url = server(move |listener| {
            let mut open = Vec::new();
            while let Ok((socket, _)) = listener.accept() {
                let _ = seen.send(());
                read_request(&socket);
                answer(&socket);
                open.push(socket);
            }
        });
        let agent = agent();
        let get = || {
            let mut response = ask(Duration::from_millis(50), || agent.get(&url).call()).unwrap();
            response.body_mut().read_to_string().unwrap()
        };
        assert_eq!(get(), "ok");
        std::thread::sleep(Duration::from_millis(80));
        let began = Instant::now();
        assert_eq!(get(), "ok");
        assert!(began.elapsed() < LIMIT, "tried the old connection");
        assert_eq!(connections.try_iter().count(), 2);
    }

    #[test]
    fn a_rested_connection_may_not_stay_silent_for_long() {
        let _alone = alone();
        let (release, released) = mpsc::channel::<()>();
        let url = server(move |listener| {
            let (mut socket, _) = listener.accept().unwrap();
            read_request(&socket);
            socket
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 9\r\n\r\nok")
                .unwrap();
            let _ = released.recv();
        });
        let mut body = agent().get(&url).call().unwrap().into_body().into_reader();
        let mut out = [0; 9];
        std::io::Read::read_exact(&mut body, &mut out[..2]).unwrap();
        let began = Instant::now();
        let silent = read_rested(LIMIT, || std::io::Read::read(&mut body, &mut out));
        assert!(silent.is_err());
        assert!(began.elapsed() < LIMIT * 5);
        drop(release);
    }

    #[test]
    fn a_plain_request_is_never_repeated_or_cut_short() {
        let _alone = alone();
        let (seen, requests) = mpsc::channel();
        let url = server(move |listener| {
            let (socket, _) = listener.accept().unwrap();
            for wait in [Duration::ZERO, LIMIT * 3] {
                if !read_request(&socket) {
                    return;
                }
                seen.send(()).unwrap();
                std::thread::sleep(wait);
                answer(&socket);
            }
        });
        let agent = agent();
        assert_eq!(get(&agent, &url).0.unwrap(), "ok");
        // For example a library edit: it does not go through `ask`.
        let mut response = agent.post(&url).send_empty().unwrap();
        assert_eq!(response.body_mut().read_to_string().unwrap(), "ok");
        assert_eq!(requests.try_iter().count(), 2);
    }

    #[test]
    #[ignore = "real-time loopback measurement of stale recovery and slow warm catalog responses"]
    fn bench_stale_recovery_and_warm_catalog_response() {
        let _alone = alone();

        fn bench_agent() -> ureq::Agent {
            // Match the app's 12 s response timeout so the 6 s catalog limit can fire first.
            ureq::Agent::with_parts(
                ureq::Agent::config_builder()
                    .timeout_recv_response(Some(Duration::from_secs(12)))
                    .max_idle_age(BENCH_MAX_IDLE)
                    .build(),
                connector(),
                ureq::unversioned::resolver::DefaultResolver::default(),
            )
        }

        fn stale_server(seen: mpsc::Sender<()>) -> String {
            server(move |listener| {
                while let Ok((socket, _)) = listener.accept() {
                    let _ = seen.send(());
                    std::thread::spawn(move || {
                        if !read_request(&socket) {
                            return;
                        }
                        answer(&socket);
                        if read_request(&socket) {
                            // Keep the stale connection open without answering.
                            std::thread::sleep(Duration::from_secs(30));
                        }
                    });
                }
            })
        }

        fn get(agent: &ureq::Agent, url: &str) -> Result<String, ureq::Error> {
            agent
                .get(url)
                .call()
                .and_then(|mut response| response.body_mut().read_to_string())
        }

        reset_shared_state();
        let (old_seen, old_connections) = mpsc::channel();
        let old_url = stale_server(old_seen);
        let old_agent = bench_agent();
        assert_eq!(get(&old_agent, &old_url).unwrap(), "ok");

        let (trial_seen, trial_connections) = mpsc::channel();
        let trial_url = stale_server(trial_seen);
        let trial_agent = bench_agent();
        assert_eq!(get(&trial_agent, &trial_url).unwrap(), "ok");

        let (final_seen, final_connections) = mpsc::channel();
        let final_url = stale_server(final_seen);
        let final_agent = bench_agent();
        assert_eq!(get(&final_agent, &final_url).unwrap(), "ok");

        // Warm connections now sit idle past the catalog recency window.
        std::thread::sleep(CATALOG_RECENT + Duration::from_millis(100));
        println!(
            "\n=== STALE / WARM BENCH (FIRST_ANSWER={}ms CATALOG_FIRST_ANSWER={}ms CATALOG_RECENT={}ms) ===",
            FIRST_ANSWER.as_millis(),
            CATALOG_FIRST_ANSWER.as_millis(),
            CATALOG_RECENT.as_millis()
        );

        reset_shared_state();
        let mut old_attempts = 0;
        let began = Instant::now();
        let body = ask(BENCH_MAX_IDLE, || {
            old_attempts += 1;
            get(&old_agent, &old_url)
        });
        let old_took = began.elapsed();
        assert_eq!(body.unwrap(), "ok");
        println!(
            "stale_silent_old_2s:   elapsed={:>5}ms attempts={} connections={}",
            old_took.as_millis(),
            old_attempts,
            old_connections.try_iter().count()
        );
        assert!(old_took >= FIRST_ANSWER && old_attempts == 2);

        reset_shared_state();
        let mut trial_attempts = 0;
        let began = Instant::now();
        let body = ask_within(CATALOG_FIRST_ANSWER, BENCH_MAX_IDLE, || {
            trial_attempts += 1;
            get(&trial_agent, &trial_url)
        });
        let trial_took = began.elapsed();
        assert_eq!(body.unwrap(), "ok");
        println!(
            "stale_silent_trial_6s: elapsed={:>5}ms attempts={} connections={}",
            trial_took.as_millis(),
            trial_attempts,
            trial_connections.try_iter().count()
        );
        assert!(trial_took >= CATALOG_FIRST_ANSWER && trial_attempts == 2);

        reset_shared_state();
        let final_attempts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let final_attempts_bg = Arc::clone(&final_attempts);
        let final_agent_bg = final_agent.clone();
        let final_url_bg = final_url.clone();
        let began = Instant::now();
        let body = ask_catalog(BENCH_MAX_IDLE, move || {
            final_attempts_bg.fetch_add(1, Ordering::SeqCst);
            get(&final_agent_bg, &final_url_bg)
        });
        let final_took = began.elapsed();
        assert_eq!(body.unwrap(), "ok");
        let final_attempts = final_attempts.load(Ordering::SeqCst);
        println!(
            "stale_silent_final:    elapsed={:>5}ms attempts={} connections={}",
            final_took.as_millis(),
            final_attempts,
            final_connections.try_iter().count()
        );
        assert!(final_took < FIRST_ANSWER && final_attempts == 1);

        reset_shared_state();
        let healthy_url = server(move |listener| {
            let (socket, _) = listener.accept().unwrap();
            if read_request(&socket) {
                answer(&socket);
            }
            if read_request(&socket) {
                std::thread::sleep(BENCH_WARM_DELAY);
                answer(&socket);
            }
            std::thread::sleep(Duration::from_secs(1));
        });
        let healthy_agent = bench_agent();
        assert_eq!(get(&healthy_agent, &healthy_url).unwrap(), "ok");
        let healthy_attempts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let healthy_attempts_bg = Arc::clone(&healthy_attempts);
        let healthy_agent_bg = healthy_agent.clone();
        let healthy_url_bg = healthy_url.clone();
        let began = Instant::now();
        let body = ask_catalog(BENCH_MAX_IDLE, move || {
            healthy_attempts_bg.fetch_add(1, Ordering::SeqCst);
            get(&healthy_agent_bg, &healthy_url_bg)
        });
        let healthy_took = began.elapsed();
        assert_eq!(body.unwrap(), "ok");
        let healthy_attempts = healthy_attempts.load(Ordering::SeqCst);
        println!(
            "warm_healthy_2300ms:  elapsed={:>5}ms attempts={}",
            healthy_took.as_millis(),
            healthy_attempts
        );
        assert!(healthy_took >= BENCH_WARM_DELAY && healthy_took < Duration::from_secs(4));
    }

    const MOST: Duration = Duration::from_secs(90);

    #[test]
    fn a_dead_connection_rules_out_the_ones_kept_before_it() {
        let mut state = State {
            last_dead: None,
            links: None,
            links_at: None,
        };
        assert_eq!(state.usable_idle_age(MOST, 6), MOST);
        state.last_dead = Some(Instant::now());
        std::thread::sleep(Duration::from_millis(20));
        let age = state.usable_idle_age(MOST, 6);
        assert!(age >= Duration::from_millis(20) && age < MOST, "{age:?}");
        assert_eq!(
            state.usable_idle_age(Duration::from_millis(5), 6),
            Duration::from_millis(5)
        );
    }

    #[test]
    fn a_link_change_rules_out_every_kept_connection() {
        let mut state = State {
            last_dead: None,
            links: None,
            links_at: None,
        };
        assert_eq!(state.usable_idle_age(MOST, 6), MOST, "nothing to compare");
        assert_eq!(state.usable_idle_age(MOST, 6), MOST);
        assert!(state.usable_idle_age(MOST, 8) < Duration::from_secs(1));
    }

    #[test]
    fn link_changes_are_read_at_most_once_per_second() {
        let mut state = State {
            last_dead: None,
            links: None,
            links_at: None,
        };
        let start = Instant::now();
        let reads = std::cell::Cell::new(0);
        let mut sample = |millis, links| {
            state.link_usable_idle_age(MOST, start + Duration::from_millis(millis), || {
                reads.set(reads.get() + 1);
                links
            })
        };
        assert_eq!(sample(0, 6), MOST);
        assert_eq!(sample(500, 8), MOST);
        assert_eq!(sample(999, 8), MOST);
        assert_eq!(reads.get(), 1);

        // Changed counters are observed on the first request after each interval.
        assert_eq!(sample(1000, 8), Duration::ZERO);
        assert_eq!(sample(1400, 12), Duration::from_millis(400));
        assert_eq!(reads.get(), 2);
        assert_eq!(sample(2000, 12), Duration::ZERO);
        assert_eq!(reads.get(), 3);
    }
}
