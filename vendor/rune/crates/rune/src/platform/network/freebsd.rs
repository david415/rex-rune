//! FreeBSD network reachability monitor (Rex Rune patch, `vendor/rune/README.md#freebsd`).
//!
//! The Linux monitor's shape on FreeBSD's own interfaces: a non-blocking `PF_ROUTE` routing
//! socket (which receives `RTM_IFINFO`, `RTM_NEWADDR`, `RTM_ADD`, ... for every interface,
//! address and route change) on a background thread with a `pipe2` shutdown channel. Each wake
//! probes the interfaces with `getifaddrs` and hands them to the same classifier as Linux, with
//! no route tables, so it judges by the usable non-loopback interfaces (the Linux monitor's own
//! fallback when `/proc/net/route` cannot be read).

#![allow(unsafe_code)]

use std::ffi::CStr;
use std::thread::JoinHandle;

use crate::NetworkStatus;

use super::{LinuxIfaceInfo, NetworkEmit, NetworkGate, classify_linux_snapshot};

/// Maximum routing messages drained per `poll` wake to bound per-burst work.
const MAX_ROUTE_DRAIN: usize = 64;
/// `<net/if_types.h>` `IFT_ETHER`.
const IFT_ETHER: u8 = 0x06;
/// `<net/if_types.h>` `IFT_IEEE80211`.
const IFT_IEEE80211: u8 = 0x47;
/// The classifier's Linux `ARPHRD_*` numbers for the two kinds it tells apart.
const ARPHRD_ETHER: u32 = 1;
const ARPHRD_LOOPBACK: u32 = 772;

struct OwnedFd(libc::c_int);

impl Drop for OwnedFd {
    fn drop(&mut self) {
        if self.0 >= 0 {
            // SAFETY: `self.0` is an open file descriptor exclusively owned by `OwnedFd`.
            unsafe { libc::close(self.0) };
        }
    }
}

/// Interface flags and link data from one `getifaddrs` walk, as the Linux classifier reads them.
fn probe_interfaces() -> Vec<LinuxIfaceInfo> {
    let mut head: *mut libc::ifaddrs = std::ptr::null_mut();
    // SAFETY: `head` is a valid out-pointer; on success it owns a list freed below.
    if unsafe { libc::getifaddrs(&raw mut head) } != 0 {
        return Vec::new();
    }
    let mut ifaces: Vec<LinuxIfaceInfo> = Vec::new();
    let mut cursor = head;
    while !cursor.is_null() {
        // SAFETY: `cursor` is a node of the list `getifaddrs` returned, live until freed.
        let ifa = unsafe { &*cursor };
        cursor = ifa.ifa_next;
        if ifa.ifa_name.is_null() || ifa.ifa_addr.is_null() {
            continue;
        }
        // SAFETY: `ifa_addr` is non-null and points at a `sockaddr` of the node.
        if i32::from(unsafe { (*ifa.ifa_addr).sa_family }) != libc::AF_LINK || ifa.ifa_data.is_null() {
            continue;
        }
        // SAFETY: `ifa_name` is a NUL-terminated interface name.
        let name = unsafe { CStr::from_ptr(ifa.ifa_name) }.to_string_lossy().into_owned();
        // SAFETY: for `AF_LINK` entries FreeBSD's `ifa_data` is the interface's `struct if_data`.
        let data = unsafe { &*ifa.ifa_data.cast::<libc::if_data>() };
        let flags = ifa.ifa_flags as libc::c_int;
        let up = flags & libc::IFF_UP != 0 && flags & libc::IFF_RUNNING != 0;
        let carrier = match i32::from(data.ifi_link_state) {
            libc::LINK_STATE_UP => Some(true),
            libc::LINK_STATE_DOWN => Some(false),
            _ => None,
        };
        let loopback = flags & libc::IFF_LOOPBACK != 0;
        let virtual_ether = ["bridge", "epair", "lagg", "tap", "vlan", "wg"]
            .iter()
            .any(|prefix| name.starts_with(prefix));
        let devtype = if name.starts_with("bridge") {
            Some("bridge".to_owned())
        } else if name.starts_with("vlan") {
            Some("vlan".to_owned())
        } else {
            None
        };
        ifaces.push(LinuxIfaceInfo {
            operstate: if up { "up" } else { "down" }.to_owned(),
            carrier,
            arp_type: if loopback {
                Some(ARPHRD_LOOPBACK)
            } else if data.ifi_type == IFT_ETHER {
                Some(ARPHRD_ETHER)
            } else {
                None
            },
            has_wireless: data.ifi_type == IFT_IEEE80211 || name.starts_with("wlan"),
            devtype,
            has_device: data.ifi_type == IFT_ETHER && !virtual_ether,
            name,
        });
    }
    // SAFETY: `head` came from a successful `getifaddrs` and is freed once.
    unsafe { libc::freeifaddrs(head) };
    ifaces
}

fn probe_freebsd_network() -> NetworkStatus {
    classify_linux_snapshot("", "", &probe_interfaces())
}

fn open_route_socket() -> Option<OwnedFd> {
    // SAFETY: Creates a non-blocking, close-on-exec routing socket for every address family.
    let fd = unsafe {
        libc::socket(
            libc::PF_ROUTE,
            libc::SOCK_RAW | libc::SOCK_NONBLOCK | libc::SOCK_CLOEXEC,
            libc::AF_UNSPEC,
        )
    };
    (fd >= 0).then_some(OwnedFd(fd))
}

fn open_shutdown_pipe() -> Option<(OwnedFd, OwnedFd)> {
    let mut fds = [-1 as libc::c_int; 2];
    // SAFETY: `fds` is a valid writable `[c_int; 2]` for `pipe2`.
    if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_NONBLOCK | libc::O_CLOEXEC) } < 0 {
        return None;
    }
    Some((OwnedFd(fds[0]), OwnedFd(fds[1])))
}

fn drain_route(fd: libc::c_int) {
    let mut buf = [0u8; 4096];
    for _ in 0..MAX_ROUTE_DRAIN {
        // SAFETY: `fd` is our open non-blocking routing socket and `buf` is a writable buffer.
        let n = unsafe { libc::recv(fd, buf.as_mut_ptr().cast(), buf.len(), libc::MSG_DONTWAIT) };
        if n <= 0 {
            if n < 0 && std::io::Error::last_os_error().raw_os_error() == Some(libc::EINTR) {
                continue;
            }
            break;
        }
    }
}

fn watch_loop(route: OwnedFd, shutdown_read: OwnedFd, emit: NetworkEmit) {
    let mut gate = NetworkGate::new();
    if let Some(initial) = gate.observe(probe_freebsd_network()) {
        emit(initial);
    }
    let mut pfds = [
        libc::pollfd { fd: route.0, events: libc::POLLIN, revents: 0 },
        libc::pollfd { fd: shutdown_read.0, events: libc::POLLIN, revents: 0 },
    ];
    loop {
        pfds[0].revents = 0;
        pfds[1].revents = 0;
        // SAFETY: `pfds` holds two valid open file descriptors for the duration of `poll`.
        let rc = unsafe { libc::poll(pfds.as_mut_ptr(), pfds.len() as libc::nfds_t, -1) };
        if rc < 0 {
            if std::io::Error::last_os_error().raw_os_error() == Some(libc::EINTR) {
                continue;
            }
            break;
        }
        if pfds[1].revents != 0 {
            break;
        }
        if pfds[0].revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL) != 0 {
            break;
        }
        if pfds[0].revents & libc::POLLIN != 0 {
            drain_route(route.0);
            if let Some(changed) = gate.observe(probe_freebsd_network()) {
                emit(changed);
            }
        }
    }
}

/// Active FreeBSD `PF_ROUTE` network monitor, under the Linux monitor's name so the platform
/// code above it is shared. Signals the shutdown pipe and joins the worker on `Drop`.
pub(crate) struct LinuxNetworkWatch {
    shutdown_write: Option<OwnedFd>,
    thread: Option<JoinHandle<()>>,
}

impl LinuxNetworkWatch {
    pub(crate) fn new(emit: NetworkEmit) -> Option<Self> {
        let route = open_route_socket()?;
        let (shutdown_read, shutdown_write) = open_shutdown_pipe()?;
        let thread = std::thread::Builder::new()
            .name("rune-net-watch".into())
            .spawn(move || watch_loop(route, shutdown_read, emit))
            .ok()?;
        Some(Self { shutdown_write: Some(shutdown_write), thread: Some(thread) })
    }
}

impl Drop for LinuxNetworkWatch {
    fn drop(&mut self) {
        if let Some(write_fd) = self.shutdown_write.take() {
            let byte = 1u8;
            // SAFETY: `write_fd.0` is an open non-blocking pipe write end; writing 1 byte wakes
            // `poll` immediately, and dropping `write_fd` closes the write end (EOF).
            _ = unsafe { libc::write(write_fd.0, (&raw const byte).cast(), 1) };
            drop(write_fd);
        }
        if let Some(thread) = self.thread.take()
            && thread.join().is_err()
        {
            eprintln!("rune: FreeBSD network watcher thread panicked");
        }
    }
}
