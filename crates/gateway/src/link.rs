//! The link to the primary host: connect, send the birth, hand leases to the
//! control loop, and connect again whenever the link drops.

use std::io;
use std::time::Duration;

use governor_core::lease::{BootNonce, IssuerId, Lease};
use governor_core::units::Watts;
use governor_uplink::{FromHost, FromSite, Receiver};
use tokio::io::BufReader;
use tokio::net::TcpStream;
use tokio::sync::{mpsc, watch};
use tracing::{info, warn};

/// How long to wait before connecting again.
const RETRY: Duration = Duration::from_secs(1);

pub struct Link {
    pub upstream: String,
    pub site: String,
    pub boot_nonce: BootNonce,
    /// The last lease sequence the controller accepted, for each birth.
    pub last_sequence: watch::Receiver<Option<u32>>,
    pub leases: mpsc::Sender<Lease>,
}

impl Link {
    /// Keeps the link up for as long as the gateway runs. Each outage is
    /// logged once, not once per attempt.
    pub async fn run(self) {
        let mut outage_logged = false;
        loop {
            match TcpStream::connect(&self.upstream).await {
                Ok(stream) => {
                    outage_logged = false;
                    match self.session(stream).await {
                        Ok(()) => warn!("the host closed the link"),
                        Err(e) => warn!("lost the link: {e}"),
                    }
                }
                Err(e) if !outage_logged => {
                    warn!(upstream = %self.upstream, "can't reach the host, trying every second: {e}");
                    outage_logged = true;
                }
                Err(_) => {}
            }
            tokio::time::sleep(RETRY).await;
        }
    }

    /// One connection, from the birth until it drops.
    async fn session(&self, stream: TcpStream) -> io::Result<()> {
        let (read, mut write) = stream.into_split();
        let birth = FromSite::Birth {
            site: self.site.clone(),
            boot_nonce: self.boot_nonce.0,
            last_lease_sequence: *self.last_sequence.borrow(),
        };
        governor_uplink::send(&mut write, &birth).await?;
        info!(upstream = %self.upstream, "connected, birth sent");

        let mut receiver = Receiver::new(BufReader::new(read));
        loop {
            match receiver.next::<FromHost>().await {
                Ok(Some(FromHost::Lease {
                    issuer,
                    boot_nonce,
                    sequence,
                    setpoint_w,
                    duration_ms,
                })) => {
                    let lease = Lease {
                        issuer: IssuerId(issuer),
                        boot_nonce: BootNonce(boot_nonce),
                        sequence,
                        setpoint: Watts(setpoint_w),
                        duration: Duration::from_millis(duration_ms.into()),
                    };
                    if self.leases.send(lease).await.is_err() {
                        // The control loop has stopped.
                        return Ok(());
                    }
                }
                Ok(None) => return Ok(()),
                Err(e) if e.kind() == io::ErrorKind::InvalidData => {
                    warn!("skipped a line from the host: {e}");
                }
                Err(e) => return Err(e),
            }
        }
    }
}
