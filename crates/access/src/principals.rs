//! The lines that say what each role may do: the gateway's
//! `AuthorizedPrincipalsFile`, the relay's, and the relay's line for a site's
//! tunnel key. Each is options, then the principal or key, in sshd(8)'s
//! authorized_keys format.

use crate::grant::{Role, principal, site_ok};

/// Whether `text` is `ADDRESS:PORT` with an IPv4 address: the PLC on the
/// field network has a static one.
pub fn plc_ok(text: &str) -> bool {
    let Some((address, port)) = text.rsplit_once(':') else {
        return false;
    };
    address.parse::<std::net::Ipv4Addr>().is_ok()
        && port.parse::<u16>().is_ok_and(|p| p > 0)
        && !port.starts_with('0')
}

/// The gateway's principals file for `site`. The `plc` role is there only
/// if the site has a PLC to reach, at `plc` (`ADDRESS:PORT`).
///
/// `shell`: `restrict` turns off forwarding, the agent, X11 and the
/// terminal; `pty` gives the terminal back. `plc`: `restrict`, then port
/// forwarding to the one address only, and `/bin/false` as the command, since
/// `restrict` doesn't stop a command from running.
pub fn gateway(site: &str, plc: Option<&str>) -> Result<String, String> {
    if !site_ok(site) {
        return Err(format!("{site} can't be a site's name"));
    }
    let mut lines = format!("restrict,pty {}\n", principal(site, Role::Shell));
    if let Some(plc) = plc {
        if !plc_ok(plc) {
            return Err(format!("{plc} isn't an IPv4 ADDRESS:PORT"));
        }
        lines.push_str(&format!(
            "restrict,port-forwarding,permitopen=\"{plc}\",command=\"/bin/false\" {}\n",
            principal(site, Role::Plc)
        ));
    }
    Ok(lines)
}

/// The relay's principals file: each site's principals may open a forward
/// to that site's port on the relay's loopback, the tunnel's far end, and
/// nothing else. So a grant for one site opens no other at the relay either.
pub fn relay(sites: &[(String, u16)]) -> Result<String, String> {
    let mut lines = String::new();
    for (site, port) in sites {
        if !site_ok(site) || *port == 0 {
            return Err(format!("{site}:{port} isn't a site and a port"));
        }
        for role in Role::ALL {
            lines.push_str(&format!(
                "restrict,port-forwarding,permitopen=\"127.0.0.1:{port}\",command=\"/bin/false\" {}\n",
                principal(site, role)
            ));
        }
    }
    Ok(lines)
}

/// The relay's authorized_keys line for a site's tunnel key: it may listen
/// on its one port on the relay's loopback, and do nothing else. The relay's
/// sshd_config gives the tunnel user remote forwarding only
/// (`AllowTcpForwarding remote`), so the key can't open forwards either.
pub fn tunnel(site: &str, port: u16, key: (&str, &str)) -> Result<String, String> {
    if !site_ok(site) || port == 0 {
        return Err(format!("{site}:{port} isn't a site and a port"));
    }
    Ok(format!(
        "restrict,port-forwarding,permitlisten=\"127.0.0.1:{port}\",command=\"/bin/false\" {} {} {site}-tunnel\n",
        key.0, key.1
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_gateways_roles() {
        assert_eq!(
            gateway("bench-1", Some("10.98.0.10:502")).unwrap(),
            "restrict,pty bench-1.shell\n\
             restrict,port-forwarding,permitopen=\"10.98.0.10:502\",command=\"/bin/false\" bench-1.plc\n"
        );
        assert_eq!(
            gateway("bench-1", None).unwrap(),
            "restrict,pty bench-1.shell\n"
        );
    }

    #[test]
    fn nothing_but_an_address_goes_in_permitopen() {
        for bad in [
            "10.98.0.10",
            "10.98.0.10:0",
            "10.98.0.10:0502",
            "plc:502",
            "10.98.0.10:502\" ,command=\"sh",
            "10.98.0.*:502",
            "[::1]:502",
        ] {
            assert!(gateway("bench-1", Some(bad)).is_err(), "{bad}");
        }
        assert!(gateway("bench 1", None).is_err());
    }

    #[test]
    fn the_relay_gives_each_site_its_own_port() {
        let lines = relay(&[("bench-1".into(), 22001), ("bench-2".into(), 22002)]).unwrap();
        assert_eq!(lines.lines().count(), 4);
        assert!(
            lines.contains("permitopen=\"127.0.0.1:22002\",command=\"/bin/false\" bench-2.plc")
        );
        assert!(!lines.contains("22001\",command=\"/bin/false\" bench-2"));
    }

    #[test]
    fn a_tunnel_key_listens_on_its_port_only() {
        let line = tunnel("bench-1", 22001, ("ssh-ed25519", "AAAA")).unwrap();
        assert_eq!(
            line,
            "restrict,port-forwarding,permitlisten=\"127.0.0.1:22001\",command=\"/bin/false\" ssh-ed25519 AAAA bench-1-tunnel\n"
        );
    }
}
