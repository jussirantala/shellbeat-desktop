//! Opening an SSH connection to a source. Every SSH path of the app goes through [`open_source`], so a server with an
//! alternative address (for example a VPN address next to the LAN one) is reached the same way everywhere.
//!
//! Host keys: the alternative address is accepted only when it presents the key pinned for the main address. With no
//! pin on the main address it is not used at all. A key nobody has seen is never trusted automatically.

use std::collections::{BTreeSet, HashSet};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, UdpSocket};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, mpsc};
use std::time::{Duration, Instant};

use crate::model::SftpSource;
use crate::ssh::{Auth, DEFAULT_CONNECT_TIMEOUT, SshClient, SshError, SshTarget, Status};

/// The other address starts after this, or as soon as the first one fails.
const HEAD_START: Duration = Duration::from_millis(1500);

const ALTERNATIVE_MISMATCH: &str =
    "The alternative address presents a different host key than the main address. It was not used.";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Address {
    Main,
    Alternative,
}

impl Address {
    fn other(self) -> Self {
        match self {
            Self::Main => Self::Alternative,
            Self::Alternative => Self::Main,
        }
    }
}

pub fn has_alternative(source: &SftpSource) -> bool {
    !source.alt_host.is_empty()
}

pub fn alternative_port(source: &SftpSource) -> u16 {
    if source.alt_port > 0 {
        source.alt_port
    } else {
        source.port
    }
}

/// What opening a source needs besides its settings. No `Debug`: it holds secrets.
#[derive(Clone)]
pub struct ConnectContext {
    pub auth: Auth,
    /// The pinned host key of the main address, `None` when it is not trusted yet.
    pub main_pin: Option<String>,
    pub preference: Arc<AddressPreference>,
}

pub struct Connected<T = SshClient> {
    pub client: T,
    pub used: Address,
    /// The main address was tried and presented another key than the pinned one.
    pub main_key_changed: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConnectError {
    pub error: SshError,
    /// The address that `error` belongs to.
    pub reported: Address,
    /// The alternative was not tried because the main address has no trusted key yet.
    pub alternative_skipped: bool,
}

/// Text for a host key problem reported by [`open_source`].
pub fn host_key_problem_text(error: &ConnectError) -> &'static str {
    match (error.error.status, error.reported) {
        (Status::HostKeyMismatch, Address::Alternative) => ALTERNATIVE_MISMATCH,
        (Status::HostKeyMismatch, Address::Main) => {
            "WARNING: the server's host key has changed. Scanning was stopped."
        }
        _ => "The server's host key is not trusted yet. Test the connection to review it.",
    }
}

struct Plan<'a> {
    has_alternative: bool,
    main_pin: Option<&'a str>,
    preferred: Address,
    head_start: Duration,
}

/// Tries the preferred address first and the other one after the head start, or as soon as the first fails with a
/// connection or host key problem (never after a failed login: the same credentials go to the same server). The first
/// to connect wins; the other is cancelled and closed.
///
/// `connect` gets the address, the key it has to present and its own cancel flag.
fn race<T: Send>(
    plan: &Plan,
    cancel: &AtomicBool,
    connect: impl Fn(Address, Option<&str>, &AtomicBool) -> Result<T, SshError> + Sync,
) -> Result<Connected<T>, ConnectError> {
    let pin = plan.main_pin.filter(|pin| !pin.is_empty());
    let both = plan.has_alternative && pin.is_some();
    let fail = |error, reported| ConnectError {
        error,
        reported,
        alternative_skipped: plan.has_alternative && !both,
    };
    let cancelled = || cancel.load(Ordering::Relaxed);
    if cancelled() {
        return Err(fail(SshError::cancelled(), Address::Main));
    }
    if !both {
        return match connect(Address::Main, pin, cancel) {
            _ if cancelled() => Err(fail(SshError::cancelled(), Address::Main)),
            Ok(client) => Ok(Connected {
                client,
                used: Address::Main,
                main_key_changed: false,
            }),
            Err(error) => Err(fail(error, Address::Main)),
        };
    }

    let first = plan.preferred;
    let second = first.other();
    let stop = AtomicBool::new(false);
    let mut winner = None;
    // Indexed by address.
    let mut errors: [Option<SshError>; 2] = [None, None];
    let (sender, results) = mpsc::channel();
    std::thread::scope(|scope| {
        let start = |which| {
            let (sender, connect, stop) = (sender.clone(), &connect, &stop);
            scope.spawn(move || {
                let _ = sender.send((which, connect(which, pin, stop)));
            });
        };
        start(first);
        let second_at = Instant::now() + plan.head_start;
        let mut second_started = false;
        while !cancelled() {
            match results.recv_timeout(Duration::from_millis(20)) {
                Ok((which, Ok(client))) => {
                    winner = Some((which, client));
                    break;
                }
                Ok((which, Err(error))) => errors[which as usize] = Some(error),
                Err(_) => {}
            }
            let first_error = errors[first as usize].as_ref();
            if !second_started {
                match first_error {
                    Some(error) if error.status == Status::AuthFailed => break,
                    Some(error) if error.status == Status::ProtocolError => break,
                    None if Instant::now() < second_at => {}
                    _ => {
                        start(second);
                        second_started = true;
                    }
                }
            } else if first_error.is_some() && errors[second as usize].is_some() {
                break;
            }
        }
        stop.store(true, Ordering::Relaxed);
    });
    for (which, result) in results.try_iter() {
        errors[which as usize] = result.err(); // a late success is closed here
    }
    if cancelled() {
        return Err(fail(SshError::cancelled(), Address::Main));
    }
    let [main, alternative] = errors;
    if let Some((used, client)) = winner {
        return Ok(Connected {
            client,
            used,
            main_key_changed: main.is_some_and(|e| e.status == Status::HostKeyMismatch),
        });
    }
    // Report the main address, unless it simply could not be reached and the alternative got further.
    Err(match (main, alternative) {
        (Some(main), Some(alternative))
            if main.status == Status::ConnectFailed
                && alternative.status != Status::ConnectFailed =>
        {
            fail(alternative_error(alternative), Address::Alternative)
        }
        (None, Some(alternative)) => fail(alternative_error(alternative), Address::Alternative),
        (Some(main), _) => fail(main, Address::Main),
        (None, None) => fail(SshError::cancelled(), Address::Main),
    })
}

fn alternative_error(mut error: SshError) -> SshError {
    if error.status == Status::HostKeyMismatch {
        error.message = ALTERNATIVE_MISMATCH.into();
    }
    error
}

/// Opens a connection to the source through whichever of its addresses works.
pub fn open_source(
    source: &SftpSource,
    context: &ConnectContext,
    cancel: &AtomicBool,
) -> Result<Connected, ConnectError> {
    let plan = Plan {
        has_alternative: has_alternative(source),
        main_pin: context.main_pin.as_deref(),
        preferred: context.preference.preferred(&source.id),
        head_start: HEAD_START,
    };
    let connected = race(&plan, cancel, |which, pin, stop| {
        let (host, port) = match which {
            Address::Main => (&source.host, source.port),
            Address::Alternative => (&source.alt_host, alternative_port(source)),
        };
        let target = SshTarget {
            host: host.clone(),
            port,
            user: source.user.clone(),
            auth: context.auth.clone(),
            connect_timeout: DEFAULT_CONNECT_TIMEOUT,
        };
        SshClient::open(&target, pin, stop)
    })?;
    if plan.has_alternative {
        let preference = &context.preference;
        preference.worked(&source.id, connected.used, connected.main_key_changed);
    }
    Ok(connected)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PreferenceEvent {
    /// The source now uses the other address.
    SelectionChanged(String),
    WarningChanged,
    /// The ids of the sources whose alternative address goes first, to be saved for the next launch.
    Save(HashSet<String>),
}

/// The address that worked last, per source. Forgotten when the network changes, so that the next connection tries both
/// addresses again.
pub struct AddressPreference {
    state: Mutex<PreferenceState>,
    on_event: Box<dyn Fn(PreferenceEvent) + Send + Sync>,
}

#[derive(Default)]
struct PreferenceState {
    alternative_first: HashSet<String>,
    /// `alternative_first` without the guesses of `transport_failed`.
    saved: HashSet<String>,
    in_use: HashSet<String>,
    main_key_warnings: HashSet<String>,
}

fn set(ids: &mut HashSet<String>, id: &str, present: bool) -> bool {
    if present {
        ids.insert(id.to_owned())
    } else {
        ids.remove(id)
    }
}

impl AddressPreference {
    /// `saved` is what the last [`PreferenceEvent::Save`] held. `on_event` is called from any thread.
    pub fn new(
        saved: HashSet<String>,
        on_event: impl Fn(PreferenceEvent) + Send + Sync + 'static,
    ) -> Self {
        Self {
            state: Mutex::new(PreferenceState {
                alternative_first: saved.clone(),
                saved,
                ..Default::default()
            }),
            on_event: Box::new(on_event),
        }
    }

    fn state(&self) -> MutexGuard<'_, PreferenceState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn preferred(&self, id: &str) -> Address {
        if self.state().alternative_first.contains(id) {
            Address::Alternative
        } else {
            Address::Main
        }
    }

    pub fn worked(&self, id: &str, address: Address, main_key_changed: bool) {
        let alternative = address == Address::Alternative;
        let mut state = self.state();
        set(&mut state.alternative_first, id, alternative);
        let selection = set(&mut state.in_use, id, alternative);
        // An older warning stays until the main address works again.
        let warning = (main_key_changed || !alternative)
            && set(&mut state.main_key_warnings, id, alternative);
        let save = set(&mut state.saved, id, alternative).then(|| state.saved.clone());
        drop(state);
        self.emit(id, selection, warning, save);
    }

    /// The connection broke: the other address goes first next time.
    pub fn transport_failed(&self, id: &str) {
        let mut state = self.state();
        let flipped = !state.alternative_first.contains(id);
        set(&mut state.alternative_first, id, flipped);
    }

    /// The source was edited or removed.
    pub fn forget(&self, id: &str) {
        let mut state = self.state();
        state.alternative_first.remove(id);
        let selection = state.in_use.remove(id);
        let warning = state.main_key_warnings.remove(id);
        let save = state.saved.remove(id).then(|| state.saved.clone());
        drop(state);
        self.emit(id, selection, warning, save);
    }

    pub fn network_changed(&self) {
        let mut state = self.state();
        state.alternative_first.clear();
        let had_saved = !std::mem::take(&mut state.saved).is_empty();
        drop(state);
        self.emit("", false, false, had_saved.then(HashSet::new));
    }

    /// The last connection of this session used the alternative address.
    pub fn alternative_in_use(&self, id: &str) -> bool {
        self.state().in_use.contains(id)
    }

    /// The main address presented a changed host key and the trusted alternative was used instead. The user sees
    /// "WARNING: the main address (%1) presented a changed host key. Connected through the trusted alternative address."
    pub fn has_main_key_warning(&self, id: &str) -> bool {
        self.state().main_key_warnings.contains(id)
    }

    fn emit(&self, id: &str, selection: bool, warning: bool, save: Option<HashSet<String>>) {
        if selection {
            (self.on_event)(PreferenceEvent::SelectionChanged(id.to_owned()));
        }
        if warning {
            (self.on_event)(PreferenceEvent::WarningChanged);
        }
        if let Some(saved) = save {
            (self.on_event)(PreferenceEvent::Save(saved));
        }
    }
}

/// Notices network changes: another address for internet traffic, or an interface (such as a VPN) that comes or goes.
/// Call `check` every few seconds.
pub struct NetworkWatcher {
    network: Network,
}

#[derive(Default, PartialEq)]
struct Network {
    routes: [Option<IpAddr>; 2],
    interfaces: BTreeSet<IpAddr>,
}

impl Network {
    fn now() -> Self {
        // Link-local addresses come and go by themselves and lead to no server.
        let interfaces = if_addrs::get_if_addrs().unwrap_or_default().into_iter();
        Self {
            routes: local_addresses(),
            interfaces: interfaces
                .filter(|interface| !interface.is_loopback() && !interface.is_link_local())
                .map(|interface| interface.ip())
                .collect(),
        }
    }
}

impl NetworkWatcher {
    #[allow(clippy::new_without_default)] // it reads the network state
    pub fn new() -> Self {
        Self {
            network: Network::now(),
        }
    }

    /// Forgets the address preferences when the network changed since the last call.
    pub fn check(&mut self, preference: &AddressPreference) {
        self.update(Network::now(), preference);
    }

    fn update(&mut self, network: Network, preference: &AddressPreference) {
        if network != self.network {
            self.network = network;
            preference.network_changed();
        }
    }
}

/// Connecting a UDP socket sends nothing, it only picks the route. The targets are documentation addresses.
fn local_addresses() -> [Option<IpAddr>; 2] {
    let route = |any: IpAddr, target: IpAddr| {
        let socket = UdpSocket::bind((any, 0)).ok()?;
        socket.connect((target, 9)).ok()?;
        Some(socket.local_addr().ok()?.ip())
    };
    [
        route(
            Ipv4Addr::UNSPECIFIED.into(),
            Ipv4Addr::new(192, 0, 2, 1).into(),
        ),
        route(
            Ipv6Addr::UNSPECIFIED.into(),
            Ipv6Addr::new(0x2001, 0xdb8, 0, 0, 0, 0, 0, 1).into(),
        ),
    ]
}

#[cfg(test)]
mod tests {
    use super::Address::{Alternative, Main};
    use super::*;
    use crate::ssh::test_server::{PASS, TestServer, USER};

    const KEY_A: &str = "SHA256:AAAA";
    const KEY_B: &str = "SHA256:BBBB";
    const LONG: Duration = Duration::from_secs(5);

    /// What a fake address does: takes `delay` (forever: until cancelled), then does not answer (no key) or presents
    /// its key, which has to equal the expected one to get in.
    #[derive(Clone, Copy)]
    struct Behaviour {
        delay: Duration,
        key: Option<&'static str>,
        auth_fails: bool,
    }

    const DOWN: Behaviour = Behaviour {
        delay: Duration::ZERO,
        key: None,
        auth_fails: false,
    };
    const HANG: Behaviour = Behaviour {
        delay: Duration::MAX,
        ..DOWN
    };

    const fn up(key: &'static str, delay_ms: u64) -> Behaviour {
        Behaviour {
            delay: Duration::from_millis(delay_ms),
            key: Some(key),
            auth_fails: false,
        }
    }

    #[derive(Default)]
    struct Record {
        created: Mutex<Vec<(Address, Option<String>)>>,
        aborted: Mutex<Vec<Address>>,
    }

    impl Record {
        fn created(&self) -> Vec<Address> {
            self.created.lock().unwrap().iter().map(|c| c.0).collect()
        }

        fn aborted(&self) -> Vec<Address> {
            self.aborted.lock().unwrap().clone()
        }
    }

    fn run(
        plan: &Plan,
        main: Behaviour,
        alternative: Behaviour,
        cancel: &AtomicBool,
        record: &Record,
    ) -> Result<Connected<()>, ConnectError> {
        race(plan, cancel, |which, pin, stop| {
            let created = (which, pin.map(str::to_owned));
            record.created.lock().unwrap().push(created);
            let behaviour = if which == Main { main } else { alternative };
            let start = Instant::now();
            while start.elapsed() < behaviour.delay {
                if stop.load(Ordering::Relaxed) {
                    record.aborted.lock().unwrap().push(which);
                    return Err(SshError::cancelled());
                }
                std::thread::yield_now();
            }
            let fail = |status, message: &str| {
                let mut error = SshError::new(status, message);
                error.fingerprint = behaviour.key.map(str::to_owned);
                Err(error)
            };
            match (behaviour.key, pin) {
                (None, _) => fail(Status::ConnectFailed, "Cannot connect to server"),
                (_, None) => fail(Status::HostKeyUnknown, ""),
                (Some(key), Some(pin)) if key != pin => {
                    fail(Status::HostKeyMismatch, "The host key has changed")
                }
                _ if behaviour.auth_fails => {
                    fail(Status::AuthFailed, "Password authentication failed")
                }
                _ => Ok(()),
            }
        })
    }

    fn plan(preferred: Address, head_start: Duration) -> Plan<'static> {
        Plan {
            has_alternative: true,
            main_pin: Some(KEY_A),
            preferred,
            head_start,
        }
    }

    fn ms(ms: u64) -> Duration {
        Duration::from_millis(ms)
    }

    fn connect(
        plan: &Plan,
        main: Behaviour,
        alternative: Behaviour,
    ) -> (Result<Connected<()>, ConnectError>, Record) {
        let record = Record::default();
        let result = run(plan, main, alternative, &AtomicBool::new(false), &record);
        (result, record)
    }

    #[test]
    fn main_works() {
        let (result, record) = connect(&plan(Main, LONG), up(KEY_A, 0), up(KEY_A, 0));
        assert_eq!(result.unwrap().used, Main);
        assert_eq!(record.created(), [Main]);
    }

    #[test]
    fn alternative_takes_over_as_soon_as_main_fails() {
        let start = Instant::now();
        let (result, record) = connect(&plan(Main, LONG), DOWN, up(KEY_A, 0));
        assert_eq!(result.unwrap().used, Alternative);
        assert!(start.elapsed() < ms(2000));
        // It had to present the key of the main address.
        let created = record.created.lock().unwrap();
        assert_eq!(created[1], (Alternative, Some(KEY_A.into())));
    }

    #[test]
    fn slow_main_loses_and_is_stopped() {
        let (result, record) = connect(&plan(Main, ms(50)), HANG, up(KEY_A, 0));
        assert_eq!(result.unwrap().used, Alternative);
        assert_eq!(record.aborted(), [Main]);
    }

    #[test]
    fn main_beats_a_running_alternative() {
        let (result, record) = connect(&plan(Main, ms(30)), up(KEY_A, 300), HANG);
        assert_eq!(result.unwrap().used, Main);
        assert_eq!(record.created(), [Main, Alternative]);
        assert_eq!(record.aborted(), [Alternative]);
    }

    fn preference() -> AddressPreference {
        AddressPreference::new(HashSet::new(), |_| {})
    }

    #[test]
    fn remembered_alternative_goes_first() {
        let preference = preference();
        assert_eq!(preference.preferred("id"), Main);
        preference.worked("id", Alternative, false);
        assert_eq!(preference.preferred("id"), Alternative);
        assert!(preference.alternative_in_use("id"));
        let remembered = plan(preference.preferred("id"), LONG);
        let (result, record) = connect(&remembered, up(KEY_A, 0), up(KEY_A, 0));
        assert_eq!(result.unwrap().used, Alternative);
        assert_eq!(record.created(), [Alternative]);
        // A broken connection: the other address goes first.
        preference.transport_failed("id");
        assert_eq!(preference.preferred("id"), Main);
        preference.transport_failed("id");
        assert_eq!(preference.preferred("id"), Alternative);
        preference.worked("id", Main, false);
        assert!(!preference.alternative_in_use("id"));
    }

    #[test]
    fn network_change_forgets() {
        let preference = preference();
        preference.worked("one", Alternative, false);
        preference.worked("two", Alternative, false);
        preference.network_changed();
        assert_eq!(preference.preferred("one"), Main);
        assert_eq!(preference.preferred("two"), Main);
    }

    #[test]
    fn a_vpn_that_leaves_the_default_route_alone_is_noticed() {
        let preference = preference();
        let lan: IpAddr = [192, 0, 2, 7].into();
        let vpn: IpAddr = [198, 51, 100, 7].into();
        let network = |interfaces: &[IpAddr]| Network {
            routes: [Some(lan), None],
            interfaces: interfaces.iter().copied().collect(),
        };
        let mut watcher = NetworkWatcher {
            network: network(&[lan]),
        };
        for (interfaces, forgotten) in [
            (&[lan][..], false),
            (&[lan, vpn], true),
            (&[vpn, lan], false),
            (&[lan], true),
        ] {
            preference.worked("one", Alternative, false);
            watcher.update(network(interfaces), &preference);
            assert_eq!(preference.preferred("one") == Main, forgotten);
        }
        // The real network has every route's address on some interface.
        let now = Network::now();
        for route in now
            .routes
            .into_iter()
            .flatten()
            .filter(|ip| !ip.is_loopback())
        {
            assert!(now.interfaces.contains(&route));
        }
    }

    #[test]
    fn alternative_with_another_key_is_rejected() {
        let (result, _) = connect(&plan(Main, LONG), DOWN, up(KEY_B, 0));
        let failure = result.err().unwrap();
        assert_eq!(failure.error.status, Status::HostKeyMismatch);
        assert_eq!(failure.reported, Alternative);
        assert_eq!(failure.error.fingerprint.as_deref(), Some(KEY_B));
        assert_eq!(failure.error.message, ALTERNATIVE_MISMATCH);
        assert_eq!(host_key_problem_text(&failure), ALTERNATIVE_MISMATCH);
    }

    #[test]
    fn changed_main_key_warns_when_the_alternative_works() {
        let (result, _) = connect(&plan(Main, LONG), up(KEY_B, 0), up(KEY_A, 0));
        let connected = result.unwrap();
        assert!(connected.used == Alternative && connected.main_key_changed);

        let (sender, events) = mpsc::channel();
        let preference = AddressPreference::new(HashSet::new(), move |e| sender.send(e).unwrap());
        let selection = PreferenceEvent::SelectionChanged("id".into());
        preference.worked("id", Alternative, true);
        let save = PreferenceEvent::Save(HashSet::from(["id".into()]));
        let warning = PreferenceEvent::WarningChanged;
        let expected = [selection.clone(), warning.clone(), save];
        assert_eq!(events.try_iter().collect::<Vec<_>>(), expected);
        assert!(preference.has_main_key_warning("id"));
        preference.worked("id", Alternative, false); // the main address was not checked again
        assert_eq!(events.try_iter().count(), 0);
        assert!(preference.has_main_key_warning("id"));
        preference.worked("id", Main, false);
        let expected = [selection, warning, PreferenceEvent::Save(HashSet::new())];
        assert_eq!(events.try_iter().collect::<Vec<_>>(), expected);
        assert!(!preference.has_main_key_warning("id"));
    }

    #[test]
    fn no_pin_means_no_alternative() {
        let no_pin = Plan {
            main_pin: None,
            ..plan(Main, ms(10))
        };
        let (result, record) = connect(&no_pin, DOWN, up(KEY_A, 0));
        assert!(result.err().unwrap().alternative_skipped);
        assert_eq!(record.created(), [Main]);
        let (result, record) = connect(&no_pin, up(KEY_A, 0), up(KEY_A, 0));
        let failure = result.err().unwrap();
        assert_eq!(failure.error.status, Status::HostKeyUnknown);
        assert_eq!(failure.error.fingerprint.as_deref(), Some(KEY_A));
        assert_eq!((failure.reported, record.created()), (Main, vec![Main]));
    }

    #[test]
    fn a_single_address_ignores_the_preference() {
        let single = Plan {
            has_alternative: false,
            ..plan(Alternative, ms(10))
        };
        let (result, record) = connect(&single, up(KEY_A, 0), up(KEY_A, 0));
        assert_eq!(result.unwrap().used, Main);
        assert_eq!(record.created(), [Main]);
        let failure = connect(&single, DOWN, up(KEY_A, 0)).0.err().unwrap();
        assert_eq!(failure.error.status, Status::ConnectFailed);
        assert!(!failure.alternative_skipped);
        let failure = connect(&single, up(KEY_B, 0), DOWN).0.err().unwrap();
        assert_eq!(failure.error.status, Status::HostKeyMismatch);
    }

    #[test]
    fn failed_login_does_not_try_the_other_address() {
        let refused = Behaviour {
            auth_fails: true,
            ..up(KEY_A, 0)
        };
        let (result, record) = connect(&plan(Main, LONG), refused, up(KEY_A, 0));
        assert_eq!(result.err().unwrap().error.status, Status::AuthFailed);
        assert_eq!(record.created(), [Main]);
    }

    #[test]
    fn both_down_reports_main() {
        let (result, record) = connect(&plan(Main, ms(10)), DOWN, DOWN);
        let failure = result.err().unwrap();
        assert_eq!(failure.reported, Main);
        assert_eq!(failure.error.message, "Cannot connect to server");
        assert_eq!(record.created().len(), 2);
    }

    #[test]
    fn cancel_abandons_everything() {
        for (has_alternative, main_pin, attempts) in
            [(true, Some(KEY_A), 2), (true, None, 1), (false, None, 1)]
        {
            let plan = Plan {
                has_alternative,
                main_pin,
                ..plan(Main, Duration::ZERO)
            };
            let cancel = AtomicBool::new(false);
            let record = Record::default();
            let result = std::thread::scope(|scope| {
                let result = scope.spawn(|| run(&plan, HANG, HANG, &cancel, &record));
                while record.created().len() < attempts {
                    std::thread::yield_now();
                }
                cancel.store(true, Ordering::Relaxed);
                result.join().unwrap()
            });
            assert_eq!(result.err().unwrap().error, SshError::cancelled());
            assert_eq!(record.aborted().len(), attempts);
            let unused = Record::default();
            assert!(run(&plan, HANG, HANG, &cancel, &unused).is_err());
            assert!(unused.created().is_empty());
        }
    }

    #[test]
    fn saved_preference() {
        let next = AddressPreference::new(HashSet::from(["id".into()]), |_| {});
        assert_eq!(next.preferred("id"), Alternative);
        assert!(!next.alternative_in_use("id")); // not in use until it connects
        next.worked("id", Alternative, false);
        next.forget("id");
        assert!(next.preferred("id") == Main && !next.alternative_in_use("id"));
    }

    #[test]
    fn real_connection_through_the_alternative() {
        let server = TestServer::start(|_, _| None);
        let other = TestServer::start(|_, _| None);
        let mut source = SftpSource {
            id: "id".into(),
            host: "127.0.0.1".into(),
            port: other.port,
            user: USER.into(),
            alt_host: "127.0.0.1".into(),
            alt_port: server.port,
            ..Default::default()
        };
        let context = ConnectContext {
            auth: Auth::Password(PASS.into()),
            main_pin: Some(server.fingerprint.clone()),
            preference: Arc::new(preference()),
        };
        let go = AtomicBool::new(false);
        let connected = open_source(&source, &context, &go).ok().unwrap();
        assert!(connected.used == Alternative && connected.main_key_changed);
        assert!(context.preference.has_main_key_warning("id"));
        // Neither a changed main address nor an impostor on the alternative one gets the password.
        source.port = server.port;
        source.alt_port = other.port;
        let elsewhere = ConnectContext {
            main_pin: Some(KEY_A.into()),
            ..context
        };
        let failure = open_source(&source, &elsewhere, &go).err().unwrap();
        assert_eq!(failure.error.status, Status::HostKeyMismatch);
        assert_eq!((server.logins().len(), other.logins().len()), (1, 0));
    }

    #[test]
    fn alternative_port_falls_back_to_the_main_port() {
        let mut source = SftpSource {
            alt_host: "vpn.example".into(),
            ..Default::default()
        };
        assert!(has_alternative(&source));
        assert_eq!(alternative_port(&source), 22);
        source.alt_port = 2200;
        assert_eq!(alternative_port(&source), 2200);
    }
}
