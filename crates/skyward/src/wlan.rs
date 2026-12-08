//! The phone's WLAN inside the recovery, on a thread of its own: the driver
//! brought up, the phone's own wpa_supplicant joining networks, and an
//! address asked for over DHCP and kept. The screen is told how things
//! stand each time that changes.

use anyhow::{bail, ensure, Context, Result};
use skyward_config::{Firmware, Service as Helper, Wlan as Config};
use skyward_net::dhcp::{self, Kept, Lease};
use skyward_net::http::Servers;
use skyward_net::iface;
use skyward_net::reach::{self, Reach};
use skyward_net::supplicant::{self, Bss, Control, Event as Told, Security};
use skyward_net::wlan::{self, Joined, Link, Next, Power, Stage, Traffic, Wlan};
use skyward_sys::worker::{self, Teller};
use std::fs;
use std::net::Ipv4Addr;
use std::os::fd::RawFd;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command as Process, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

/// The first folder the firmware loader looks in that a recovery can
/// write.
const FIRMWARE: &str = "/etc/firmware";

/// Where a partition a firmware file is read from is mounted meanwhile.
const PARTITIONS: &str = "/skyward/wlan";

/// Where the partition the chip's calibration data lies on is mounted while
/// it is read.
const SETTINGS: &str = "/skyward/wlan-settings";

/// The supplicant's settings, and the folder of its control socket, in the
/// recovery service's own folder.
const HOME: &str = "/skyward/run/supplicant";

/// The user the supplicant takes on as it starts, who has to be able to
/// make its socket.
const WIFI: u32 = 1010;

/// How long the driver may take to make its interface, the chip's firmware
/// loading meanwhile.
const INTERFACE_WAIT: Duration = Duration::from_secs(20);

/// How many times the chip is asked to come up: the first ask is made before
/// the chip has been calibrated, and one the driver refuses is asked again
/// once the calibration has had the time the phone's own system gives it.
const WRITE_TRIES: u32 = 3;

/// How long a program is given to answer the firmware loader, in seconds. The
/// phone's own programs answer in milliseconds; the loader's own minute is
/// what a request no program answers is stuck on.
const LOADER_SECONDS: &str = "1";

/// How often the interface is looked for, and asked to be taken up.
const INTERFACE_POLL: Duration = Duration::from_millis(100);

/// How long the supplicant may take to open its control socket.
const SOCKET_WAIT: Duration = Duration::from_secs(10);

/// How long the supplicant gets to end once asked to.
const END_WAIT: Duration = Duration::from_secs(3);

/// How often a network joined is read for its signal.
const POLL: Duration = Duration::from_secs(5);

/// How often what went over the interface is counted, for how fast it
/// goes.
const TRAFFIC: Duration = Duration::from_secs(1);

/// How long after the network gave no address it is asked again.
const RETRY: Duration = Duration::from_secs(10);

/// What the screen asks of the WLAN.
pub enum Command {
    On,
    Off,
    Scan,
    Join { ssid: Vec<u8>, name: String, security: Security, password: String },
    Leave,
}

/// What comes to the thread: a command, how asking for an address went,
/// how far the network joined reaches, or that the screen has let the
/// thread go.
enum Inbox {
    Command(Command),
    Address(u64, Result<Asked>),
    Reach(u64, Reach),
    End,
}

enum Asked {
    Got(Lease),
    Kept(Kept),
}

/// What the thread tells the screen: how the WLAN stands, or how fast data
/// went over it in the last second.
enum Report {
    Wlan(Wlan),
    Traffic(Traffic),
}

pub struct Worker {
    /// What the thread is asked, each of which wakes it.
    inbox: Teller<Inbox>,
    /// What the screen is told. The thread is waited for once it has been
    /// asked to end.
    worker: worker::Worker<Report>,
}

impl Worker {
    /// Start the thread, with the WLAN off. `modules` are the folders the
    /// driver's modules are found in, `libraries` the bundle of the vendor
    /// interface's libraries, and `servers` where the DNS servers the
    /// network gives are kept for whoever looks names up.
    pub fn start(cfg: Config, modules: Vec<PathBuf>, libraries: Option<PathBuf>, servers: Servers) -> Result<Worker> {
        let (inbox, asked) = worker::telling().context("make the WLAN thread's inbox")?;
        let back = inbox.clone();
        let worker = worker::Worker::start("wlan", move |tell| {
            let mut s = Station { cfg, modules, libraries, servers, state: Wlan::default(), running: None, back, tell };
            s.run(&asked);
        })?;
        Ok(Worker { inbox, worker })
    }

    pub fn send(&self, c: Command) {
        self.inbox.tell(Inbox::Command(c));
    }

    /// Readable while the screen has something to be told.
    pub fn fd(&self) -> RawFd {
        self.worker.fd()
    }

    /// How the WLAN stands now, and how fast data went over it in the last
    /// second, each if told since the last call.
    pub fn told(&self) -> (Option<Wlan>, Option<Traffic>) {
        let (mut wlan, mut traffic) = (None, None);
        for report in self.worker.events() {
            match report {
                Report::Wlan(w) => wlan = Some(w),
                Report::Traffic(t) => traffic = Some(t),
            }
        }
        (wlan, traffic)
    }
}

impl Drop for Worker {
    /// The WLAN goes off with the thread.
    fn drop(&mut self) {
        self.inbox.tell(Inbox::End);
    }
}

/// The supplicant running, and the address the network gave.
struct Running {
    child: Child,
    control: Control,
    monitor: Control,
    mac: [u8; 6],
    found: Vec<Bss>,
    lease: Option<Held>,
    /// The thread asking for an address or to keep one, and its number;
    /// what an earlier one answers is let go.
    asking: Option<(u64, Arc<AtomicBool>)>,
    asked: u64,
    /// The number of the last look at how far the network reaches; what an
    /// earlier one finds is let go.
    probed: u64,
    /// When to ask for an address again after the network gave none.
    retry_at: Option<Instant>,
    polled_at: Instant,
    /// What had gone over the interface when last counted, while it has an
    /// address.
    counted: Option<Counted>,
}

/// The interface's totals in and out, in bytes, and when they were read.
#[derive(Clone, Copy)]
struct Counted {
    at: Instant,
    rx: u64,
    tx: u64,
}

/// A lease, when it was given, and how far keeping it has come: 0 asks its
/// server at the renewal time, 1 any server at the rebinding time, 2 lets
/// it go when it runs out.
struct Held {
    lease: Lease,
    at: Instant,
    phase: u8,
}

impl Held {
    fn due(&self) -> Instant {
        let after = match self.phase {
            0 => self.lease.renew,
            1 => self.lease.rebind,
            _ => self.lease.seconds,
        };
        self.at + Duration::from_secs(after.into())
    }
}

struct Station {
    cfg: Config,
    modules: Vec<PathBuf>,
    libraries: Option<PathBuf>,
    servers: Servers,
    state: Wlan,
    running: Option<Running>,
    /// What a thread asking for an address, or looking how far the
    /// network reaches, answers to: the thread's own inbox.
    back: Teller<Inbox>,
    tell: Teller<Report>,
}

impl Station {
    fn run(&mut self, asked: &worker::Told<Inbox>) {
        let mut told = self.state.clone();
        loop {
            let mut fds = vec![libc::pollfd { fd: asked.fd(), events: libc::POLLIN, revents: 0 }];
            if let Some(r) = &self.running {
                fds.push(libc::pollfd { fd: r.monitor.fd(), events: libc::POLLIN, revents: 0 });
            }
            let timeout = self.next().map_or(-1, |at| at.saturating_duration_since(Instant::now()).as_millis().min(60_000) as i32);
            if unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, timeout) } < 0 {
                let e = std::io::Error::last_os_error();
                assert_eq!(e.kind(), std::io::ErrorKind::Interrupted, "poll the WLAN thread's inputs: {e}");
            }
            for message in asked.take() {
                match message {
                    Inbox::Command(c) => self.command(c),
                    Inbox::Address(n, answer) => self.addressed(n, answer),
                    Inbox::Reach(n, reach) => self.reached(n, reach),
                    Inbox::End => return self.off(),
                }
            }
            self.listen();
            self.timers();
            if self.state != told {
                told = self.state.clone();
                self.tell.tell(Report::Wlan(told.clone()));
            }
        }
    }

    /// The soonest a timer is due.
    fn next(&self) -> Option<Instant> {
        let r = self.running.as_ref()?;
        let poll = matches!(self.state.joined, Some(Joined { stage: Stage::Connected(_), .. })).then(|| r.polled_at + POLL);
        let count = r.lease.as_ref().map(|_| r.counted.map_or_else(Instant::now, |c| c.at + TRAFFIC));
        [r.lease.as_ref().filter(|_| r.asking.is_none()).map(Held::due), r.retry_at, poll, count].into_iter().flatten().min()
    }

    fn command(&mut self, c: Command) {
        match c {
            Command::On => self.on(),
            Command::Off => self.off(),
            Command::Scan => {
                if let Some(r) = &self.running {
                    // A scan under way answers FAIL-BUSY, and its results
                    // come all the same.
                    if let Err(e) = r.control.ask("SCAN") {
                        self.lost(e);
                    }
                }
            }
            Command::Join { ssid, name, security, password } => {
                self.unaddress();
                let mut joined = Joined { ssid, name, security, stage: Stage::Joining };
                if let Err(e) = self.join(&joined, &password) {
                    let _ = skyward_sys::kmsg(&format!("joining {} failed: {e:#}", joined.name));
                    joined.stage = Stage::Failed;
                }
                self.state.joined = Some(joined);
            }
            Command::Leave => {
                self.unaddress();
                if let Some(r) = &self.running
                    && let Err(e) = r.control.order("REMOVE_NETWORK all")
                {
                    self.lost(e);
                }
                self.state.joined = None;
            }
        }
    }

    fn on(&mut self) {
        if self.running.is_some() {
            return;
        }
        self.state.power = Power::Starting;
        self.tell.tell(Report::Wlan(self.state.clone()));
        match self.start() {
            Ok(r) => {
                self.running = Some(r);
                self.state.power = Power::On;
                self.command(Command::Scan);
            }
            Err(e) => {
                let _ = skyward_sys::kmsg(&format!("the WLAN did not come up: {e:#}"));
                what_the_kernel_said();
                self.state.power = Power::Failed(format!("{e:#}"));
            }
        }
    }

    fn start(&self) -> Result<Running> {
        bring_up(&self.cfg, &self.modules)?;
        let mut child = start_supplicant(&self.cfg, self.libraries.as_deref())?;
        let socket = Path::new(HOME).join("sockets").join(&self.cfg.interface);
        let connected = (|| -> Result<(Control, Control)> {
            let control = Control::open(&socket)?;
            ensure!(control.ask("PING")?.trim_end() == "PONG", "wpa_supplicant does not answer PING");
            let monitor = Control::open(&socket)?;
            monitor.attach()?;
            Ok((control, monitor))
        })();
        let (control, monitor) = match connected {
            Ok(both) => both,
            Err(e) => {
                end(&mut child, None);
                return Err(e);
            }
        };
        let mac = iface::hardware_address(&self.cfg.interface)?;
        Ok(Running {
            child,
            control,
            monitor,
            mac,
            found: Vec::new(),
            lease: None,
            asking: None,
            asked: 0,
            probed: 0,
            retry_at: None,
            polled_at: Instant::now(),
            counted: None,
        })
    }

    fn off(&mut self) {
        self.unaddress();
        if let Some(mut r) = self.running.take() {
            end(&mut r.child, Some(&r.control));
        }
        if let Err(e) = iface::set_up(&self.cfg.interface, false) {
            let _ = skyward_sys::kmsg(&format!("{e:#}"));
        }
        self.state = Wlan::default();
    }

    /// The supplicant no longer answers: the WLAN is off, and why is said.
    fn lost(&mut self, e: anyhow::Error) {
        let _ = skyward_sys::kmsg(&format!("the WLAN went away: {e:#}"));
        self.off();
        self.state.power = Power::Failed(format!("{e:#}"));
    }

    fn join(&self, joined: &Joined, password: &str) -> Result<()> {
        let r = self.running.as_ref().context("the WLAN is off")?;
        r.control.order("REMOVE_NETWORK all")?;
        let id: u32 = r.control.ask("ADD_NETWORK")?.trim().parse().context("wpa_supplicant numbered the network with no number")?;
        // One the last scan did not see may hide its name, as one added by
        // hand may.
        let hidden = !r.found.iter().any(|b| b.ssid == joined.ssid);
        for c in supplicant::network_commands(id, &joined.ssid, joined.security, password, hidden)? {
            r.control.order(&c)?;
        }
        r.control.order(&format!("SELECT_NETWORK {id}"))
    }

    /// Read what the supplicant has told.
    fn listen(&mut self) {
        let Some(r) = &self.running else { return };
        let messages = match r.monitor.messages() {
            Ok(m) => m,
            Err(e) => return self.lost(e),
        };
        for m in messages {
            let Some(told) = supplicant::event(&m) else { continue };
            match told {
                Told::ScanResults => {
                    if let Err(e) = self.read_scan() {
                        return self.lost(e);
                    }
                }
                Told::ScanFailed => {}
                Told::Terminating => return self.lost(anyhow::anyhow!("wpa_supplicant ended")),
                other => self.joining(&other),
            }
        }
    }

    fn read_scan(&mut self) -> Result<()> {
        let r = self.running.as_mut().expect("scan results come from a supplicant running");
        let mut found = Vec::new();
        let mut first = 0;
        loop {
            let page = supplicant::bss_list(&r.control.ask(&supplicant::bss_command(first))?)?;
            let Some(last) = page.last() else { break };
            first = last.id + 1;
            found.extend(page);
        }
        self.state.networks = wlan::networks(&found);
        r.found = found;
        Ok(())
    }

    fn joining(&mut self, told: &Told) {
        let Some(j) = &mut self.state.joined else { return };
        match j.on(told) {
            Next::Show => {}
            Next::Address => self.ask_address(),
            Next::Unaddress => self.unaddress(),
            Next::Forget => {
                if let Some(r) = &self.running
                    && let Err(e) = r.control.order("REMOVE_NETWORK all")
                {
                    self.lost(e);
                }
            }
        }
    }

    /// Ask the network for an address, on a thread of its own.
    fn ask_address(&mut self) {
        let interface = self.cfg.interface.clone();
        let back = self.back.clone();
        let Some(r) = &mut self.running else { return };
        r.retry_at = None;
        if let Some((_, stop)) = r.asking.take() {
            stop.store(true, Ordering::Relaxed);
        }
        r.asked += 1;
        let n = r.asked;
        let stop = Arc::new(AtomicBool::new(false));
        r.asking = Some((n, stop.clone()));
        let mac = r.mac;
        let keeping = r.lease.as_ref().map(|h| (h.lease.clone(), h.phase));
        thread::spawn(move || {
            let answer = match keeping {
                None => dhcp::obtain(&interface, mac, &stop).map(Asked::Got),
                Some((lease, phase)) => dhcp::keep(&interface, mac, &lease, phase > 0, &stop).map(Asked::Kept),
            };
            back.tell(Inbox::Address(n, answer));
        });
    }

    fn addressed(&mut self, n: u64, answer: Result<Asked>) {
        let Some(r) = &mut self.running else { return };
        if r.asking.as_ref().map(|(m, _)| *m) != Some(n) {
            return;
        }
        r.asking = None;
        let lease = match answer {
            Ok(Asked::Got(lease)) | Ok(Asked::Kept(Kept::Kept(lease))) => lease,
            Ok(Asked::Kept(Kept::Unanswered)) => {
                if let Some(h) = &mut r.lease {
                    h.phase += 1;
                }
                return;
            }
            Ok(Asked::Kept(Kept::Refused)) => {
                self.unaddress();
                return self.ask_address();
            }
            Err(e) if e.is::<skyward_net::Stopped>() => return,
            Err(e) => {
                let _ = skyward_sys::kmsg(&format!("no address: {e:#}"));
                r.retry_at = Some(Instant::now() + RETRY);
                if let Some(j) = &mut self.state.joined {
                    j.stage = Stage::NoAddress(format!("{e:#}"));
                }
                return;
            }
        };
        let same = r.lease.as_ref().is_some_and(|h| (h.lease.address, h.lease.mask, h.lease.router) == (lease.address, lease.mask, lease.router));
        if !same
            && let Err(e) = iface::configure(&self.cfg.interface, lease.address, lease.mask, lease.router)
        {
            let _ = skyward_sys::kmsg(&format!("{e:#}"));
            r.retry_at = Some(Instant::now() + RETRY);
            if let Some(j) = &mut self.state.joined {
                j.stage = Stage::NoAddress(format!("{e:#}"));
            }
            return;
        }
        let _ = skyward_sys::kmsg(&format!(
            "{} has {} ({}) through {:?} for {} s, kept again after {} s",
            self.cfg.interface, lease.address, lease.mask, lease.router, lease.seconds, lease.renew
        ));
        *self.servers.lock().expect("the DNS servers are not held by a thread that panicked") = lease.dns.clone();
        let mut link = Link::new(&lease, r.mac);
        // An address kept keeps how far its network was found to reach; a
        // new one has it looked at.
        link.reach = match &self.state.joined {
            Some(Joined { stage: Stage::Connected(had), .. }) if same => had.reach.clone(),
            _ => None,
        };
        let look = link.reach.is_none().then(|| lease.dns.clone());
        r.lease = Some(Held { lease, at: Instant::now(), phase: 0 });
        if let Some(j) = &mut self.state.joined {
            j.stage = Stage::Connected(link);
        }
        if let Some(dns) = look {
            self.probe(dns);
        }
        self.poll_link();
    }

    /// Look how far the network joined reaches, on a thread of its own, the
    /// page's name looked up in the network's own DNS servers, `dns`.
    fn probe(&mut self, dns: Vec<Ipv4Addr>) {
        let (page, back) = (self.cfg.probe.clone(), self.back.clone());
        let Some(r) = &mut self.running else { return };
        r.probed += 1;
        let n = r.probed;
        thread::spawn(move || {
            let reach = reach::probe(&page, &dns);
            back.tell(Inbox::Reach(n, reach));
        });
    }

    fn reached(&mut self, n: u64, reach: Reach) {
        if self.running.as_ref().is_none_or(|r| r.probed != n) {
            return;
        }
        let Some(Joined { stage: Stage::Connected(link), .. }) = &mut self.state.joined else { return };
        let _ = skyward_sys::kmsg(&format!("the network on {} {reach}", self.cfg.interface));
        link.reach = Some(reach);
    }

    /// Give the address back, and stop asking for one or keeping it.
    fn unaddress(&mut self) {
        let Some(r) = &mut self.running else { return };
        r.retry_at = None;
        if let Some((_, stop)) = r.asking.take() {
            stop.store(true, Ordering::Relaxed);
        }
        if r.lease.take().is_some()
            && let Err(e) = iface::unconfigure(&self.cfg.interface)
        {
            let _ = skyward_sys::kmsg(&format!("{e:#}"));
        }
        // Nothing goes over a network left, and counting starts afresh on
        // the next one.
        if r.counted.take().is_some() {
            self.tell.tell(Report::Traffic(Traffic::default()));
        }
        self.servers.lock().expect("the DNS servers are not held by a thread that panicked").clear();
    }

    fn timers(&mut self) {
        let now = Instant::now();
        let Some(r) = &mut self.running else { return };
        if r.retry_at.is_some_and(|at| now >= at) {
            r.retry_at = None;
            return self.ask_address();
        }
        if r.asking.is_none()
            && let Some(h) = &r.lease
            && now >= h.due()
        {
            if h.phase >= 2 {
                // The lease ran out with no server to keep it.
                self.unaddress();
                if let Some(j) = &mut self.state.joined {
                    j.stage = Stage::Addressing;
                }
            }
            return self.ask_address();
        }
        if now >= r.polled_at + POLL {
            self.poll_link();
        }
        if let Some(r) = &self.running
            && r.lease.is_some()
            && r.counted.is_none_or(|c| now >= c.at + TRAFFIC)
        {
            self.count(now);
        }
    }

    /// Read what has gone over the interface, and tell how fast it went
    /// since the last reading.
    fn count(&mut self, now: Instant) {
        let stats = Path::new("/sys/class/net").join(&self.cfg.interface).join("statistics");
        let read = |name: &str| -> Result<u64> {
            let path = stats.join(name);
            let text = fs::read_to_string(&path).with_context(|| format!("read {}", path.display()))?;
            text.trim().parse().with_context(|| format!("{} holds no count", path.display()))
        };
        let (rx, tx) = match (read("rx_bytes"), read("tx_bytes")) {
            (Ok(rx), Ok(tx)) => (rx, tx),
            (Err(e), _) | (_, Err(e)) => return self.lost(e),
        };
        let Some(r) = &mut self.running else { return };
        if let Some(c) = r.counted {
            let secs = now.duration_since(c.at).as_secs_f64();
            let rate = |total: u64, before: u64| (total.saturating_sub(before) as f64 / secs).round() as u64;
            self.tell.tell(Report::Traffic(Traffic { rx: rate(rx, c.rx), tx: rate(tx, c.tx) }));
        }
        r.counted = Some(Counted { at: now, rx, tx });
    }

    /// Read the network joined for its signal and speed.
    fn poll_link(&mut self) {
        let Some(r) = &mut self.running else { return };
        r.polled_at = Instant::now();
        let Some(Joined { stage: Stage::Connected(link), .. }) = &mut self.state.joined else { return };
        // A plain STATUS has Android's supplicant tell every listener again
        // that the network is connected; this one leaves that out.
        let (signal, status) = match (r.control.ask("SIGNAL_POLL"), r.control.ask("STATUS-NO_EVENTS")) {
            (Ok(signal), Ok(status)) => (signal, status),
            (Err(e), _) | (_, Err(e)) => return self.lost(e),
        };
        let fields = supplicant::fields(&signal);
        if let Some(rssi) = fields.get("RSSI").and_then(|v| v.parse().ok()) {
            link.signal = rssi;
        }
        if let Some(f) = fields.get("FREQUENCY").and_then(|v| v.parse().ok()) {
            link.frequency = f;
        }
        link.speed = fields.get("LINKSPEED").and_then(|v| v.parse().ok());
        link.generation = supplicant::fields(&status).get("wifi_generation").and_then(|v| v.parse().ok());
    }
}

/// Load the driver where its interface is not there yet, and bring the
/// interface up.
/// What the kernel said of the WLAN, told where a later log keeps it: the
/// kernel's ring buffer holds more of a driver's say than the log a recovery
/// is taken by hand long after it does.
fn what_the_kernel_said() {
    let Ok(ran) = std::process::Command::new("/system/bin/toybox").arg("dmesg").output() else { return };
    let said = String::from_utf8_lossy(&ran.stdout);
    let about = |line: &str| {
        let line = line.to_ascii_lowercase();
        ["wlan", "pcie", "conninfra", "connsys", "mtk_axi", "wmt", "wifi"].iter().any(|word| line.contains(word))
    };
    // The last of it, not the first: what a driver says as it is brought up
    // is at the end of the buffer, and the start is the kernel's own boot.
    let lines: Vec<&str> = said.lines().filter(|line| about(line)).collect();
    for line in lines.iter().skip(lines.len().saturating_sub(60)) {
        let _ = skyward_sys::kmsg(&format!("the WLAN's driver: {}", line.trim_start_matches(['[', ' '])));
    }
}

/// What the memory the chip is given looks like in the tree the port is
/// started from: the node the driver is pointed at, and what that node is.
/// A pool that is a little unlike this computer's drivers expect, or a
/// whole region asked for at once, is what a driver that fails to take the
/// chip up says of it in a line of its own.
fn say_where_the_chip_keeps_its_memory() {
    let tree = Path::new("/proc/device-tree");
    let read = |path: &Path| std::fs::read(path).ok();
    let say = |what: String| {
        let _ = skyward_sys::kmsg(&format!("the WLAN's memory: {what}"));
    };
    let phandles = |node: &Path| {
        let mut out = std::collections::BTreeMap::new();
        if let Ok(entries) = std::fs::read_dir(node) {
            for entry in entries.flatten() {
                let Some(at) = read(&entry.path().join("phandle")) else { continue };
                let Some(word) = at.get(..4) else { continue };
                out.insert(u32::from_be_bytes([word[0], word[1], word[2], word[3]]), entry.file_name().to_string_lossy().into_owned());
            }
        }
        out
    };
    let wifi = tree.join("soc/wifi@18000000");
    let Some(cell) = read(&wifi.join("memory-region")) else {
        say("the tree gives it none".into());
        return;
    };
    let Some(word) = cell.get(..4) else { return };
    let wanted = u32::from_be_bytes([word[0], word[1], word[2], word[3]]);
    let pools = phandles(&tree.join("reserved-memory"));
    let Some(name) = pools.get(&wanted) else {
        say(format!("{wanted} is no node of the tree"));
        return;
    };
    let node = tree.join("reserved-memory").join(name);
    let mut said = vec![format!("{name}")];
    for (file, label) in [("compatible", "compatible"), ("reg", "reg"), ("size", "size"), ("alignment", "alignment")] {
        if let Some(bytes) = read(&node.join(file)) {
            let cells: Vec<String> = bytes.chunks(4).map(|c| format!("{:#x}", c.iter().fold(0u64, |acc, b| acc << 8 | u64::from(*b)))).collect();
            said.push(format!("{label} {}", cells.join(" ")));
        }
    }
    for flag in ["no-map", "reusable"] {
        if node.join(flag).exists() {
            said.push(flag.to_string());
        }
    }
    say(said.join(", "));
}

fn bring_up(cfg: &Config, modules: &[PathBuf]) -> Result<()> {
    let net = Path::new("/sys/class/net").join(&cfg.interface);
    if !net.exists() {
        say_where_the_chip_keeps_its_memory();
        // The loader's own clock is a minute, and a file the phone does not
        // have is waited on for the whole of it when the program given the ask
        // does not answer: a second is what a program that has the file needs,
        // and a second is what a file the phone does not have costs.
        tell_the_loader_how_long_to_wait()?;
        // The files the driver asks for and the phone does not have are handed
        // by the loader to a program the recovery's own does not answer, and
        // each is waited on for a second: six names, five rounds, thirty
        // seconds before the chip is up. A file with nothing in it answers at
        // once and says the same thing the phone says, which is that it has
        // none of them.
        answer_the_loader_at_once()?;
        for file in &cfg.firmware {
            place(file)?;
        }
        for path in skyward_modules::load(modules, &cfg.modules)? {
            skyward_sys::kmsg(&format!("loaded {}", path.display()))?;
        }
        // The phone's own programs take the chip up before anything is asked
        // of it: the one that powers the connectivity subsystem it hangs on
        // is what makes its link come up.
        for helper in &cfg.helpers {
            take_up(helper)?;
        }
        // A driver the first stage took before the chip was powered has
        // probed a bus with nothing on it and will not be probed again: the
        // module is taken out and put in again below, which probes it once
        // more now that the chip answers.
        for name in &cfg.reload {
            if !Path::new("/sys/module").join(name).exists() {
                continue;
            }
            let ended = Process::new("/system/bin/toybox").args(["rmmod", name]).output().with_context(|| format!("take {name} out"))?;
            skyward_sys::kmsg(&format!("took {name} out, ending with {}", ended.status))?;
        }
        // The chip is up: what a kernel would not take before it is loaded
        // now, the phone's own system loading it on the property its power
        // program sets and no earlier.
        for path in skyward_modules::load(modules, &cfg.late_modules)? {
            skyward_sys::kmsg(&format!("loaded {}", path.display()))?;
        }
        for helper in &cfg.late_helpers {
            take_up(helper)?;
        }
        // The chip's own settings, before anything is asked of it: the
        // driver takes none of the phone's programs' calls until it has them,
        // and refuses every write to its node with no callback behind it.
        give_the_chip_its_settings(cfg)?;
        // The chip's Bluetooth half, kept open while the interface is waited
        // for: only once it has registered does the connectivity driver
        // calibrate the chip, and only once that is done will the WLAN driver
        // power it.
        let _bluetooth = wake_the_bluetooth(cfg, modules)?;
        // What the phone's own system writes to take the chip up, in its own
        // hand: the connectivity driver is told to power the chip, and the
        // driver that answers that ask powers it and probes its port on the
        // bus the host bridge drives, of its own accord. The write is only
        // taken once the chip has been calibrated, and a recovery has just
        // given the chip's Bluetooth half its port: the same write is tried
        // again until it is, as the phone's own system can wait for a chip
        // that is already calibrated by the time it asks.
        for w in &cfg.writes {
            for attempt in 1..=WRITE_TRIES {
                match write_switch(&w.path, &w.value) {
                    Ok(()) => {
                        skyward_sys::kmsg(&format!("wrote {} to {} (try {attempt})", w.value, w.path))?;
                        break;
                    }
                    // A node the chip's driver did not make is not a reason to
                    // give the whole interface up: the phone may come up
                    // without it, and the wait below says so.
                    Err(e) => skyward_sys::kmsg(&format!("could not write {} to {} (try {attempt}): {e}", w.value, w.path))?,
                }
                if attempt < WRITE_TRIES {
                    thread::sleep(Duration::from_secs(2));
                }
            }
        }
        // Only a chip that was told to come up has a bus to be looked at;
        // another phone's driver may answer on no bus at all.
        if !cfg.writes.is_empty() {
            say_what_the_bus_holds();
        }
    }
    let until = Instant::now() + INTERFACE_WAIT;
    while !net.exists() {
        ensure!(Instant::now() < until, "the driver made no {} in {} seconds", cfg.interface, INTERFACE_WAIT.as_secs());
        thread::sleep(INTERFACE_POLL);
    }
    // The driver makes its interface before it will take it up: on a cold
    // start it is still handing the chip its firmware, and the open answers
    // busy until that ends, seconds after the interface appears. Waiting
    // for the interface alone left the first try to fail, and the screen to
    // say so until the WLAN was asked for a second time.
    loop {
        match iface::set_up(&cfg.interface, true) {
            Ok(()) => return Ok(()),
            Err(e) if !still_coming_up(&e) || Instant::now() >= until => return Err(e),
            Err(_) => thread::sleep(INTERFACE_POLL),
        }
    }
}

/// Whether what the driver answered says it has the interface but is not
/// ready to have it taken up yet.
fn still_coming_up(e: &anyhow::Error) -> bool {
    e.chain().filter_map(|c| c.downcast_ref::<std::io::Error>()).any(|io| io.raw_os_error() == Some(libc::EBUSY))
}

/// Hand the chip's Bluetooth half its serial port, so its driver registers
/// with the connectivity driver: that registration is what makes the
/// connectivity driver calibrate the chip, and the WLAN driver powers nothing
/// until the calibration has run. The port is kept open for as long as the
/// interface is waited for, as the phone's own Bluetooth stack keeps it.
fn wake_the_bluetooth(cfg: &Config, modules: &[PathBuf]) -> Result<Vec<fs::File>> {
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::OpenOptionsExt;
    let Some(bluetooth) = &cfg.bluetooth else { return Ok(Vec::new()) };
    for path in skyward_modules::load(modules, std::slice::from_ref(&bluetooth.module))
        .with_context(|| format!("load {} for the chip's Bluetooth", bluetooth.module))?
    {
        skyward_sys::kmsg(&format!("loaded {}", path.display()))?;
    }
    // The number the core lists first, the number written down for the phone
    // after it: a kernel that numbers the driver's line otherwise is still
    // handed the port, and one that numbers it as the config says is handed it
    // on the first attempt.
    let lines = the_lines_the_chip_took(bluetooth.line);
    let mut held = Vec::new();
    'ports: for port in &bluetooth.ports {
        let opened = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(libc::O_NOCTTY | libc::O_NONBLOCK)
            .open(port);
        let file = match opened {
            Ok(file) => file,
            Err(e) => {
                skyward_sys::kmsg(&format!("could not open {port} for the chip's Bluetooth: {e}"))?;
                continue;
            }
        };
        for line in &lines {
            // TIOCSETD, with the line discipline the driver registered.
            let handed = unsafe { libc::ioctl(file.as_raw_fd(), 0x5423, line) };
            if handed != 0 {
                let e = std::io::Error::last_os_error();
                skyward_sys::kmsg(&format!("could not hand {port} line {line}: {e}"))?;
                continue;
            }
            // TIOCGETD, what the port is on now: the core is the one that says
            // which number a line was given, not the number asked for.
            let mut in_force: libc::c_int = -1;
            unsafe { libc::ioctl(file.as_raw_fd(), 0x5424, &mut in_force) };
            skyward_sys::kmsg(&format!(
                "handed {port} the line {line} the chip's Bluetooth takes, and the port reads {in_force}"
            ))?;
            held.push(file);
            thread::sleep(Duration::from_millis(600));
            break 'ports;
        }
    }
    Ok(held)
}

/// The numbers the tty core gave the line discipline the chip's Bluetooth
/// driver registered: the driver calls it `n_mtk`, and what the core lists it
/// under is read from the core itself, with the number written down for this
/// phone tried after it.
fn the_lines_the_chip_took(written_down: i32) -> Vec<i32> {
    let mut lines = Vec::new();
    match fs::read_to_string("/proc/tty/ldiscs") {
        Ok(listed) => {
            let said: Vec<&str> = listed.split_whitespace().collect();
            let _ = skyward_sys::kmsg(&format!("the line disciplines: {}", said.join(" ")));
            for line in listed.lines() {
                let mut words = line.split_whitespace();
                if words.next() != Some("n_mtk") {
                    continue;
                }
                if let Some(number) = words.next().and_then(|n| n.parse().ok()) {
                    lines.push(number);
                }
            }
        }
        Err(e) => {
            let _ = skyward_sys::kmsg(&format!("could not read /proc/tty/ldiscs: {e}"));
        }
    }
    if !lines.contains(&written_down) {
        lines.push(written_down);
    }
    lines
}

/// Give the firmware loader's wait a clock a recovery can afford: the phone's
/// own programs answer a file they have in milliseconds, while a file the
/// phone does not have would otherwise be waited on for the loader's whole
/// minute, which leaves the driver inside the request and the chip unpowered.
fn tell_the_loader_how_long_to_wait() -> Result<()> {
    const TIMEOUT: &str = "/sys/class/firmware/timeout";
    let was = fs::read_to_string(TIMEOUT).unwrap_or_default().trim().to_string();
    match fs::write(TIMEOUT, LOADER_SECONDS) {
        Ok(()) => skyward_sys::kmsg(&format!("a program now has {LOADER_SECONDS} s to answer the loader, not {was} s"))?,
        Err(e) => skyward_sys::kmsg(&format!("a program still has {was} s to answer the loader: {e}"))?,
    }
    Ok(())
}

/// The files the chip's driver asks the loader for that the phone does not
/// carry, and does without: a combined image of the firmware, which the driver
/// looks for before the separate files it builds from, and the settings of the
/// test and channel tables, which no phone that never ran the maker's tests
/// has. Each is waited on for a second when no program answers, and thirty of
/// those come before the chip is up.
const NOT_HERE: [&str; 6] = [
    "wifi_sigma.cfg",
    "txpowerctrl.cfg",
    "wifi_active_channel.cfg",
    "wifi_passive_channel.cfg",
    "mt6639_wifi.bin",
    "mt6639_wifi_dx3.bin",
];

/// Put a file of nothing where the loader looks first, for each name the phone
/// does not have: the loader's folder for the recovery is the first the
/// phone's own program searches, so the answer comes without a wait and says
/// what the phone says, which is that it has none of them.
fn answer_the_loader_at_once() -> Result<()> {
    fs::create_dir_all(FIRMWARE).with_context(|| format!("make {FIRMWARE}"))?;
    let mut answered = Vec::new();
    for name in NOT_HERE {
        let at = Path::new(FIRMWARE).join(name);
        if at.exists() {
            continue;
        }
        match fs::write(&at, []) {
            Ok(()) => answered.push(name),
            Err(e) => skyward_sys::kmsg(&format!("could not answer the loader for {name}: {e}"))?,
        }
    }
    if answered.is_empty() {
        skyward_sys::kmsg("the loader is answered at once for nothing new")?;
    } else {
        skyward_sys::kmsg(&format!("the loader is answered at once for {}", answered.join(", ")))?;
    }
    Ok(())
}

/// Hand the driver the chip's calibration data before the chip is asked to
/// come up: the phone's own program does it, and a driver that never got it
/// registers none of what takes the chip up, so every write to its node is
/// refused with an I/O error and the chip is never powered.
///
/// The data is not always a whole number of 256-byte blocks; the phone's own
/// program drops the last two bytes of a file that is not, and so does this,
/// byte for byte as the phone does it. The command and the data go out in one
/// call: the driver reads them as one command.
fn give_the_chip_its_settings(cfg: &Config) -> Result<()> {
    use std::io::Write;
    let Some(settings) = &cfg.nvram else { return Ok(()) };
    let at = Path::new(SETTINGS);
    fs::create_dir_all(at).with_context(|| format!("make {}", at.display()))?;
    let mounted = skyward_block::mount::mount_ro(&Path::new(skyward_block::BY_NAME).join(&settings.partition), at);
    if let Err(e) = mounted {
        let _ = skyward_block::mount::umount(at);
        return Err(e).with_context(|| format!("mount {} for the chip's settings", settings.partition));
    }
    let read = fs::read(at.join(settings.path.trim_start_matches('/')))
        .with_context(|| format!("read {} on {}", settings.path, settings.partition));
    skyward_block::mount::umount(at).with_context(|| format!("unmount {}", at.display()))?;
    let data = read?;
    let mut size = data.len();
    if size & 0xff != 0 {
        size = size.saturating_sub(2);
    }
    ensure!(size > 0 && size & 0xff == 0, "{} on {} is no whole block of settings ({} bytes)", settings.path, settings.partition, data.len());
    let mut buf = Vec::with_capacity(settings.header.len() + size);
    buf.extend_from_slice(settings.header.as_bytes());
    buf.extend_from_slice(&data[..size]);
    let mut node = fs::OpenOptions::new().write(true).open(&settings.node)
        .with_context(|| format!("open {}", settings.node))?;
    let wrote = node.write(&buf).with_context(|| format!("write the chip's settings to {}", settings.node))?;
    ensure!(wrote == buf.len(), "wrote {wrote} of {} bytes to {}", buf.len(), settings.node);
    skyward_sys::kmsg(&format!(
        "the chip's own settings: {} on {}, {} bytes, sent with {}",
        settings.path, settings.partition, size, settings.header
    ))
}

/// Write a value to a node the kernel made, and make no node where the
/// kernel made none: a plain file of the driver's name left in /dev would
/// be read as the driver having come up, and would keep its node from being
/// made later.
fn write_switch(path: &str, value: &str) -> std::io::Result<()> {
    use std::io::Write;
    let mut node = fs::OpenOptions::new().write(true).open(path)?;
    node.write_all(value.as_bytes())
}

/// What the bus holds once the chip has been told to come up: every port the
/// kernel lists below the host bridges, with what each says it is. A chip
/// that answers is a port here; a bus that is empty is a link that never
/// trained, and the kernel's own lines before this one say where it stopped.
fn say_what_the_bus_holds() {
    let ports = match fs::read_dir("/sys/bus/pci/devices") {
        Ok(ports) => ports,
        Err(e) => {
            let _ = skyward_sys::kmsg(&format!("no bus is listed to hold anything: {e}"));
            return;
        }
    };
    let field = |port: &fs::DirEntry, name: &str| {
        fs::read_to_string(port.path().join(name)).unwrap_or_default().trim().to_string()
    };
    let mut held: Vec<String> = Vec::new();
    for port in ports.flatten() {
        held.push(format!(
            "{} (vendor {}, device {})",
            port.file_name().to_string_lossy(),
            field(&port, "vendor"),
            field(&port, "device")
        ));
    }
    let _ = skyward_sys::kmsg(&match held.is_empty() {
        true => "the bus holds nothing: no port answered".to_string(),
        false => format!("the bus holds {}", held.join(", ")),
    });
}

/// Start one of the phone's own programs the chip is taken up by: the one
/// that powers it is run to its end, as the phone's init runs it, and one
/// that drives it goes on running.
fn take_up(helper: &Helper) -> Result<()> {
    let mut command = Process::new(&helper.path);
    command.args(&helper.args).current_dir("/").stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
    let mut path: Vec<String> = helper.libraries.clone();
    path.push("/vendor/lib64".into());
    path.push("/system/lib64".into());
    command.env("LD_LIBRARY_PATH", &path.join(":"));
    let mut child = command.spawn().with_context(|| format!("start {}", helper.path))?;
    if helper.oneshot {
        let ended = child.wait().with_context(|| format!("wait for {}", helper.path))?;
        skyward_sys::kmsg(&format!("{} ran, and ended with {ended}", helper.path))?;
        ensure!(ended.success(), "{} ended with {ended}", helper.path);
    } else {
        skyward_sys::kmsg(&format!("{} runs as {}", helper.path, child.id()))?;
    }
    Ok(())
}

/// Put a file the driver asks for where the firmware loader looks. One the
/// phone may be without is passed over where the phone has none, and the
/// loader then tells the driver so, as it does in the phone's own system.
fn place(file: &Firmware) -> Result<()> {
    let to = Path::new(FIRMWARE).join(&file.name);
    let dir = to.parent().expect("a firmware file is in a folder");
    fs::create_dir_all(dir).with_context(|| format!("make {}", dir.display()))?;
    let held = |path: &Path| match fs::read(path) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(e) if file.optional && e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    };
    let bytes = match &file.partition {
        None => held(Path::new(&file.path)).with_context(|| format!("read {}", file.path))?,
        Some(partition) => {
            let at = Path::new(PARTITIONS).join(partition);
            fs::create_dir_all(&at).with_context(|| format!("make {}", at.display()))?;
            skyward_block::mount::mount_ro(&Path::new(skyward_block::BY_NAME).join(partition), &at)?;
            let read = held(&at.join(&file.path)).with_context(|| format!("read {} on {partition}", file.path));
            skyward_block::mount::umount(&at)?;
            read?
        }
    };
    match bytes {
        Some(bytes) => fs::write(&to, bytes).with_context(|| format!("write {}", to.display())),
        None => skyward_sys::kmsg(&format!("the phone has no {}, and the driver starts without it", file.path)),
    }
}

/// Start the supplicant on the interface, and wait for its control socket.
/// Put the supplicant's own last words in the log: a program that ends as it
/// starts says why only in what it wrote, and a recovery keeps no console for
/// it to write to.
fn say_the_supplicants_last_words(thoughts: &Path) -> Result<()> {
    let words = fs::read_to_string(thoughts).unwrap_or_default();
    let lines: Vec<&str> = words.lines().collect();
    for line in lines.iter().rev().take(8).rev() {
        skyward_sys::kmsg(&format!("wpa_supplicant said: {}", line.trim()))?;
    }
    Ok(())
}

/// The folders the supplicant finds its libraries in, as the recovery has the
/// phone's partitions: the system partition is not at /system inside a recovery
/// but where the recovery mounts it, and a library a program needs is not
/// always in the folder the program's own linker would look in. The one the
/// supplicant cannot start without is looked for on the partitions the
/// recovery mounts, and where it was found is put first in the path and said
/// in the log, so a missing library is a line and not a program that ends for
/// no stated reason.
fn the_supplicants_libraries(cfg: &Config, extra: Option<&Path>) -> String {
    const PARTITIONS: &[&str] = &[
        "/vendor",
        "/odm",
        "/mnt/system",
        "/system_ext",
        "/product",
        "/my_product",
        "/my_stock",
        "/my_heytap",
        "/my_bigball",
        "/my_preload",
        "/my_carrier",
        "/my_region",
        "/my_company",
        "/my_engineering",
    ];
    let mut dirs: Vec<String> = Vec::new();
    let add = |dir: String, dirs: &mut Vec<String>| {
        if Path::new(&dir).is_dir() && !dirs.iter().any(|had| had == &dir) {
            dirs.push(dir);
        }
    };
    // The recovery's own system libraries come first: the supplicant on the
    // phone's vendor partition was built against that generation of them, and
    // the installed system's build of the same libraries has moved on and
    // answers calls of neither kind. What the recovery's own system does not
    // carry, the phone's system partition does, and the one it is looked for
    // by name is the netlink library the supplicant cannot start without.
    add("/system/lib64".to_string(), &mut dirs);
    add("/vendor/lib64".to_string(), &mut dirs);
    for at in where_a_library_is("libnl.so", PARTITIONS) {
        if let Some(parent) = at.parent() {
            add(parent.to_string_lossy().into_owned(), &mut dirs);
        }
    }
    // The phone's odm libraries come after the system ones it was built
    // against: its libcrypto answers the stack call the supplicant needs, but
    // not the ones the system's libssl asks for, and the system's pair is the
    // one that fits together.
    add("/odm/lib64".to_string(), &mut dirs);
    for dir in cfg.libraries.iter().cloned() {
        add(dir, &mut dirs);
    }
    add("/system_ext/lib64".to_string(), &mut dirs);
    if let Some(dir) = extra {
        add(dir.to_string_lossy().into_owned(), &mut dirs);
    }
    dirs.join(":")
}

/// Where a library lies under the folders given, four deep and no deeper: a
/// file that a program needs and its own linker would have found through a
/// configuration the recovery has none of.
fn where_a_library_is(name: &str, roots: &[&str]) -> Vec<PathBuf> {
    const DEEP: u8 = 4;
    const ENOUGH: usize = 4;
    let mut found = Vec::new();
    let mut stack: Vec<(PathBuf, u8)> = roots.iter().map(|root| (PathBuf::from(root), 0)).collect();
    while let Some((dir, deep)) = stack.pop() {
        if found.len() >= ENOUGH {
            break;
        }
        let Ok(entries) = fs::read_dir(&dir) else { continue };
        for entry in entries.flatten() {
            let Ok(kind) = entry.file_type() else { continue };
            let at = entry.path();
            if kind.is_dir() {
                if deep < DEEP {
                    stack.push((at, deep + 1));
                }
            } else if at.file_name().is_some_and(|it| it == name) {
                found.push(at);
            }
        }
    }
    found
}

fn start_supplicant(cfg: &Config, libraries: Option<&Path>) -> Result<Child> {
    let home = Path::new(HOME);
    let sockets = home.join("sockets");
    fs::create_dir_all(&sockets).with_context(|| format!("make {}", sockets.display()))?;
    fs::set_permissions(home, fs::Permissions::from_mode(0o755)).with_context(|| format!("open {} to the supplicant", home.display()))?;
    std::os::unix::fs::chown(&sockets, Some(WIFI), Some(WIFI)).with_context(|| format!("give {} to the supplicant", sockets.display()))?;
    fs::set_permissions(&sockets, fs::Permissions::from_mode(0o770)).with_context(|| format!("keep {} to the supplicant", sockets.display()))?;
    let settings = home.join("wpa_supplicant.conf");
    fs::write(&settings, format!("ctrl_interface={}\nupdate_config=0\np2p_disabled=1\npmf=1\nsae_pwe=2\n", sockets.display()))
        .with_context(|| format!("write {}", settings.display()))?;
    fs::set_permissions(&settings, fs::Permissions::from_mode(0o644)).with_context(|| format!("open {} to the supplicant", settings.display()))?;
    let socket = sockets.join(&cfg.interface);
    // One an earlier run left would answer nothing.
    if socket.exists() {
        fs::remove_file(&socket).with_context(|| format!("take away {}", socket.display()))?;
    }
    let path = the_supplicants_libraries(cfg, libraries);
    // What the supplicant says of itself is the only account of why it ends
    // as it starts: the recovery keeps it beside its own settings, and its
    // last words are put in the log when it does.
    let thoughts = home.join("wpa_supplicant.log");
    let heard = fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .open(&thoughts)
        .with_context(|| format!("open {} for the supplicant's own words", thoughts.display()))?;
    skyward_sys::kmsg(&format!(
        "the supplicant is started as {} -i {} -D nl80211 -c {}",
        cfg.supplicant,
        cfg.interface,
        settings.display()
    ))?;
    let mut child = Process::new(&cfg.supplicant)
        .args(["-i", &cfg.interface, "-D", "nl80211", "-c"])
        .arg(&settings)
        .env("LD_LIBRARY_PATH", &path)
        .current_dir("/")
        .stdin(Stdio::null())
        .stdout(Stdio::from(heard.try_clone()?))
        .stderr(Stdio::from(heard))
        .spawn()
        .with_context(|| format!("start {}", cfg.supplicant))?;
    let until = Instant::now() + SOCKET_WAIT;
    while !socket.exists() {
        if let Some(status) = child.try_wait().context("look at wpa_supplicant")? {
            say_the_supplicants_last_words(&thoughts)?;
            bail!("wpa_supplicant ended as it started: {status}");
        }
        if Instant::now() >= until {
            end(&mut child, None);
            say_the_supplicants_last_words(&thoughts)?;
            bail!("wpa_supplicant opened no control socket in {} seconds", SOCKET_WAIT.as_secs());
        }
        thread::sleep(Duration::from_millis(100));
    }
    Ok(child)
}

/// End the supplicant: asked to, where it can be, and killed after a while.
fn end(child: &mut Child, control: Option<&Control>) {
    if let Some(c) = control {
        let _ = c.ask("TERMINATE");
        let until = Instant::now() + END_WAIT;
        while Instant::now() < until {
            if let Ok(Some(_)) = child.try_wait() {
                return;
            }
            thread::sleep(Duration::from_millis(50));
        }
    }
    let _ = child.kill();
    let _ = child.wait();
}
