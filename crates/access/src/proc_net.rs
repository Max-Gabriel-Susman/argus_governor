//! Finding the sshd processes behind a login: the kernel's table of TCP
//! sockets (`/proc/net/tcp` and `/proc/net/tcp6`, proc(5)) gives the socket
//! for the connection sshd logged, by its two ends, and each process's file
//! descriptors name the sockets it holds. This module reads the table's
//! text; the reaper does the reading of `/proc`.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

/// TCP's ESTABLISHED state, as the table writes it.
pub const ESTABLISHED: u8 = 0x01;

/// One row of the table.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Socket {
    pub local: (IpAddr, u16),
    pub remote: (IpAddr, u16),
    pub state: u8,
    pub inode: u64,
}

/// A row of `/proc/net/tcp` or `/proc/net/tcp6`, or `None` for the header
/// or anything else.
pub fn socket(line: &str) -> Option<Socket> {
    let mut fields = line.split_whitespace();
    fields.next()?.strip_suffix(':')?;
    let local = endpoint(fields.next()?)?;
    let remote = endpoint(fields.next()?)?;
    let state = u8::from_str_radix(fields.next()?, 16).ok()?;
    // tx_queue:rx_queue, tr:when, retrnsmt, uid, timeout, then the inode.
    let inode = fields.nth(5)?.parse().ok()?;
    Some(Socket {
        local,
        remote,
        state,
        inode,
    })
}

/// `0100007F:08AE`: the address as the kernel holds it, each 32-bit word in
/// the machine's byte order (little-endian here), then the port.
fn endpoint(text: &str) -> Option<(IpAddr, u16)> {
    let (address, port) = text.split_once(':')?;
    let port = u16::from_str_radix(port, 16).ok()?;
    let word = |i: usize| -> Option<[u8; 4]> {
        let w = u32::from_str_radix(address.get(i * 8..i * 8 + 8)?, 16).ok()?;
        Some(w.to_le_bytes())
    };
    let address = match address.len() {
        8 => IpAddr::V4(Ipv4Addr::from(word(0)?)),
        32 => {
            let mut bytes = [0u8; 16];
            for i in 0..4 {
                bytes[i * 4..i * 4 + 4].copy_from_slice(&word(i)?);
            }
            IpAddr::V6(Ipv6Addr::from(bytes))
        }
        _ => return None,
    };
    Some((address, port))
}

/// The same address whether written as IPv4 or as IPv4 mapped into IPv6.
fn plain(address: IpAddr) -> IpAddr {
    match address {
        IpAddr::V6(v6) => v6.to_ipv4_mapped().map_or(IpAddr::V6(v6), IpAddr::V4),
        v4 => v4,
    }
}

/// The inode of the established connection to sshd on `port` from
/// `peer`, the address and port sshd logged.
pub fn find<'a>(
    sockets: impl IntoIterator<Item = &'a Socket>,
    port: u16,
    peer: (IpAddr, u16),
) -> Option<u64> {
    sockets
        .into_iter()
        .find(|s| {
            s.state == ESTABLISHED
                && s.local.1 == port
                && s.remote.1 == peer.1
                && plain(s.remote.0) == plain(peer.0)
        })
        .map(|s| s.inode)
}

/// The inode a file descriptor's link names, `socket:[INODE]`.
pub fn socket_inode(link: &str) -> Option<u64> {
    link.strip_prefix("socket:[")?
        .strip_suffix(']')?
        .parse()
        .ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    // From a machine with the gateway's sshd on 127.0.0.1:2222 and one login.
    const TCP: &str = "  sl  local_address rem_address   st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode
   0: 0100007F:08AE 00000000:0000 0A 00000000:00000000 00:00000000 00000000     0        0 31337 1 0000000000000000 100 0 0 10 0
   1: 0100007F:08AE 0100007F:A27A 01 00000000:00000000 02:000A7D62 00000000     0        0 31402 2 0000000000000000 20 4 30 10 -1
   2: 0100007F:A27A 0100007F:08AE 01 00000000:00000000 02:000A7D62 00000000     0        0 31401 2 0000000000000000 20 4 30 10 -1";
    const TCP6: &str = "  sl  local_address                         remote_address                        st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode
   0: 0000000000000000FFFF00000100007F:08AE 0000000000000000FFFF00000100007F:B000 01 00000000:00000000 00:00000000 00000000     0        0 40001 1 0000000000000000 20 4 30 10 -1
   1: 00000000000000000000000001000000:08AE 00000000000000000000000001000000:B001 01 00000000:00000000 00:00000000 00000000     0        0 40002 1 0000000000000000 20 4 30 10 -1";

    fn rows(text: &str) -> Vec<Socket> {
        text.lines().filter_map(socket).collect()
    }

    #[test]
    fn rows_read_as_addresses_ports_and_inodes() {
        let rows = rows(TCP);
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[1].local, ("127.0.0.1".parse().unwrap(), 2222));
        assert_eq!(rows[1].remote, ("127.0.0.1".parse().unwrap(), 41594));
        assert_eq!(rows[1].state, ESTABLISHED);
        assert_eq!(rows[1].inode, 31402);
        assert_eq!(rows[0].state, 0x0A);
    }

    #[test]
    fn the_login_sshd_logged_is_found_by_its_peer() {
        let rows = rows(TCP);
        let peer = ("127.0.0.1".parse().unwrap(), 41594);
        assert_eq!(find(&rows, 2222, peer), Some(31402));
        // The client's own end of the same connection isn't sshd's.
        assert_eq!(
            find(&rows, 41594, ("127.0.0.1".parse().unwrap(), 2222)),
            Some(31401)
        );
        assert_eq!(find(&rows, 2222, ("127.0.0.1".parse().unwrap(), 1)), None);
        assert_eq!(find(&rows, 22, peer), None);
    }

    #[test]
    fn ipv6_and_mapped_ipv4() {
        let rows = rows(TCP6);
        assert_eq!(rows.len(), 2);
        assert_eq!(
            find(&rows, 2222, ("127.0.0.1".parse().unwrap(), 0xB000)),
            Some(40001)
        );
        assert_eq!(
            find(&rows, 2222, ("::1".parse().unwrap(), 0xB001)),
            Some(40002)
        );
    }

    #[test]
    fn descriptor_links() {
        assert_eq!(socket_inode("socket:[31402]"), Some(31402));
        assert_eq!(socket_inode("pipe:[31402]"), None);
        assert_eq!(socket_inode("/dev/null"), None);
    }
}
