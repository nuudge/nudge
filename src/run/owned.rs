use anyhow::Result;
use std::future::Future;
use std::time::Duration;
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;
use tracing::info;

use crate::core::{BrokerHandle, HandoffStatus, SessionHost};
use crate::transport::{
    self, OwnerSeat, Pairing, PairingCodes, PairingScope, PeerAccept, RelayLeg,
};

// Long enough for the client that asked the spawner for this host to take its lease.
const CLAIM_GRACE: Duration = Duration::from_secs(30);
const HANDOFF_STATUS_CAP: usize = 8;

pub(super) struct Owner {
    claimed: oneshot::Receiver<()>,
    handoff: mpsc::UnboundedReceiver<()>,
    status: mpsc::Sender<HandoffStatus>,
    legs: Vec<RelayLeg>,
}

// Pairings are minted per launch, one room + key per scope, so rights follow the room.
// Their legs dial only on the owner's `/background`.
pub(super) fn prepare(
    relay: Option<String>,
    agent_accept: PeerAccept,
) -> Result<(OwnerSeat, Owner)> {
    let (claimed_tx, claimed) = oneshot::channel();
    let (handoff_tx, handoff) = mpsc::unbounded_channel();
    let (status, status_rx) = mpsc::channel(HANDOFF_STATUS_CAP);
    let (codes, legs) = match relay {
        None => (None, Vec::new()),
        Some(base) => {
            let full = Pairing::generate(base.clone());
            let watch = Pairing::generate_scoped(base.clone(), PairingScope::WatchOnly);
            let agent = Pairing::generate_scoped(base, PairingScope::Agent);
            let codes = PairingCodes {
                qr: full.render_qr()?,
                code: full.encode(),
                qr_watch: watch.render_qr()?,
                code_watch: watch.encode(),
                qr_agent: agent.render_qr()?,
                code_agent: agent.encode(),
            };
            let leg = |p: Pairing, peer_accept| RelayLeg {
                dial_url: p.host_dial_url(),
                profile: p.scope.profile(),
                cipher: p.cipher,
                peer_accept,
            };
            let legs = vec![
                leg(full, None),
                leg(watch, None),
                leg(agent, Some(agent_accept)),
            ];
            (Some(codes), legs)
        }
    };
    let seat = OwnerSeat {
        codes,
        claimed: claimed_tx,
        handoff: handoff_tx,
        status: status_rx,
    };
    Ok((
        seat,
        Owner {
            claimed,
            handoff,
            status,
            legs,
        },
    ))
}

pub(super) async fn run(host: SessionHost, owner: Owner) -> Result<()> {
    let broker = host.broker_handle();
    let Owner {
        claimed,
        handoff,
        status,
        legs,
    } = owner;
    let ended = {
        let broker = broker.clone();
        async move {
            tokio::select! {
                _ = broker.closed() => "the session ended",
                _ = super::daemon::shutdown_signal() => "shutdown signal received",
            }
        }
    };
    let mut dialing: Option<JoinHandle<()>> = None;
    let reason = hold(claimed, CLAIM_GRACE, handoff, ended, || {
        // Dedupes while a dial is live; a failed one has finished, so the next retries.
        if !legs.is_empty() && dialing.as_ref().is_none_or(|t| t.is_finished()) {
            dialing = Some(tokio::spawn(dial(
                legs.clone(),
                broker.clone(),
                status.clone(),
            )));
        }
    })
    .await;
    info!("stopping: {reason}");
    let _ = host.shutdown().await;
    Ok(())
}

// The session lives exactly as long as the lease: `/background` only asks for a handoff
// and keeps the lease, so a backgrounded owner keeps the session up.
async fn hold(
    claimed: oneshot::Receiver<()>,
    grace: Duration,
    mut handoff: mpsc::UnboundedReceiver<()>,
    ended: impl Future<Output = &'static str>,
    mut on_handoff: impl FnMut(),
) -> &'static str {
    tokio::pin!(ended);
    tokio::select! {
        claim = tokio::time::timeout(grace, claimed) => {
            if !matches!(claim, Ok(Ok(()))) {
                return "no owner claimed it";
            }
        }
        reason = &mut ended => return reason,
    }
    info!("owner attached");
    loop {
        tokio::select! {
            request = handoff.recv() => match request {
                Some(()) => on_handoff(),
                None => return "the owner left",
            },
            reason = &mut ended => return reason,
        }
    }
}

async fn dial(legs: Vec<RelayLeg>, broker: BrokerHandle, status: mpsc::Sender<HandoffStatus>) {
    futures::future::join_all(legs.into_iter().map(|leg| {
        transport::serve_relay_handoff(
            leg.dial_url,
            leg.cipher,
            broker.clone(),
            status.clone(),
            leg.profile,
            leg.peer_accept,
        )
    }))
    .await;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn an_unclaimed_host_gives_up_after_the_grace() {
        let (_claimed_tx, claimed) = oneshot::channel();
        let (_handoff_tx, handoff) = mpsc::unbounded_channel();
        let reason = hold(claimed, CLAIM_GRACE, handoff, std::future::pending(), || {}).await;
        assert_eq!(reason, "no owner claimed it");
    }

    #[tokio::test(start_paused = true)]
    async fn a_backgrounded_owner_keeps_it_up_until_the_lease_closes() {
        let (claimed_tx, claimed) = oneshot::channel();
        let (handoff_tx, handoff) = mpsc::unbounded_channel();
        claimed_tx.send(()).unwrap();
        let (seen_tx, mut seen) = mpsc::unbounded_channel();
        let holding = tokio::spawn(hold(
            claimed,
            CLAIM_GRACE,
            handoff,
            std::future::pending(),
            move || {
                seen_tx.send(()).unwrap();
            },
        ));

        handoff_tx.send(()).unwrap();
        handoff_tx.send(()).unwrap();
        seen.recv().await.unwrap();
        seen.recv().await.unwrap();
        tokio::time::sleep(CLAIM_GRACE * 10).await;
        assert!(!holding.is_finished(), "a handoff ended the session");

        drop(handoff_tx);
        assert_eq!(holding.await.unwrap(), "the owner left");
    }

    #[tokio::test(start_paused = true)]
    async fn a_session_that_ends_otherwise_stops_waiting() {
        let (_claimed_tx, claimed) = oneshot::channel();
        let (_handoff_tx, handoff) = mpsc::unbounded_channel();
        let reason = hold(
            claimed,
            CLAIM_GRACE,
            handoff,
            async { "the session ended" },
            || {},
        )
        .await;
        assert_eq!(reason, "the session ended");
    }
}
