//! `dst_turmoil_network_partitions_and_host_bounce`: a multi-node TCP echo
//! cluster driven by a seeded fault schedule under `turmoil`.
//!
//! The client sends an ordered stream of numbered frames and only advances its
//! checkpoint after receiving the matching echo. The driver holds, partitions,
//! repairs and bounces the server at seeded steps. Invariants:
//! - every frame is eventually delivered (no message lost forever);
//! - within one TCP connection frames arrive contiguously and in order;
//! - duplication is bounded to one resend per reconnect (at-least-once, never
//!   arbitrary duplication);
//! - the client checkpoint is durable across faults (it only advances on an
//!   exact echo).
//!
//! The whole scenario is a pure function of `seed`: `turmoil` is seeded with the
//! same value and host scheduling keeps insertion order.

use std::cell::RefCell;
use std::rc::Rc;
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use turmoil::net::{TcpListener, TcpStream};

use super::fault_injector::FaultInjector;

const PORT: u16 = 1738;
const TOTAL: u64 = 8;
const MAX_STEPS: usize = 4_000;

#[derive(Default)]
struct Shared {
    /// Number of frames acknowledged by an exact echo (durable checkpoint).
    acked: u64,
    /// Frames received by the server, one vector per accepted connection.
    server_log: Vec<Vec<u64>>,
}

type State = Rc<RefCell<Shared>>;

pub fn run(seed: u64) {
    let mut sim = turmoil::Builder::new()
        .rng_seed(seed)
        .min_message_latency(Duration::from_millis(1))
        .max_message_latency(Duration::from_millis(5))
        .build();
    let state: State = Rc::new(RefCell::new(Shared::default()));
    let mut faults = FaultInjector::new(seed);

    // Echo server: one connection at a time, echoing every frame it reads.
    let server_state = state.clone();
    sim.host("server", move || {
        let state = server_state.clone();
        async move {
            let listener = loop {
                match TcpListener::bind(("0.0.0.0", PORT)).await {
                    Ok(listener) => break listener,
                    Err(_) => tokio::time::sleep(Duration::from_millis(5)).await,
                }
            };
            while let Ok((mut sock, _)) = listener.accept().await {
                // Record frames incrementally: a host bounce mid-connection must
                // not erase what the server already received.
                let index = {
                    let mut state = state.borrow_mut();
                    state.server_log.push(Vec::new());
                    state.server_log.len() - 1
                };
                while let Ok(frame) = sock.read_u64().await {
                    state.borrow_mut().server_log[index].push(frame);
                    if sock.write_u64(frame).await.is_err() {
                        break;
                    }
                }
            }
            Ok(())
        }
    });

    // Client: reconnect on error/timeout and resend from the durable checkpoint.
    let client_state = state.clone();
    sim.client("client", async move {
        loop {
            if client_state.borrow().acked >= TOTAL {
                return Ok(());
            }
            let Ok(Ok(mut sock)) = tokio::time::timeout(
                Duration::from_millis(100),
                TcpStream::connect(("server", PORT)),
            )
            .await
            else {
                tokio::time::sleep(Duration::from_millis(5)).await;
                continue;
            };
            loop {
                let next = client_state.borrow().acked;
                if next >= TOTAL {
                    break;
                }
                if sock.write_u64(next).await.is_err() {
                    break;
                }
                match tokio::time::timeout(Duration::from_millis(100), sock.read_u64()).await {
                    Ok(Ok(echo)) => {
                        assert_eq!(
                            echo, next,
                            "seed {seed}: server echoed an out-of-order frame"
                        );
                        client_state.borrow_mut().acked += 1;
                    }
                    _ => break,
                }
            }
        }
    });

    // Seeded fault schedule, applied between simulation steps.
    // `pending` holds the step at which a hold/partition is lifted.
    let mut pending: Option<(usize, bool)> = None;
    let mut finished = false;
    for step in 0..MAX_STEPS {
        if let Some((at, partitioned)) = pending
            && step >= at
        {
            if partitioned {
                sim.repair("client", "server");
            } else {
                sim.release("client", "server");
            }
            pending = None;
        }
        if pending.is_none() && step > 0 && step % 40 == 0 {
            match faults.below(5) {
                0 => {
                    sim.hold("client", "server");
                    pending = Some((step + 20, false));
                }
                1 => {
                    sim.partition("client", "server");
                    pending = Some((step + 20, true));
                }
                2 => sim.bounce("server"),
                3 => {
                    sim.bounce("server");
                    sim.partition("client", "server");
                    pending = Some((step + 20, true));
                }
                _ => {}
            }
        }
        finished = sim.step().expect("simulation step");
        if finished {
            break;
        }
    }
    assert!(
        finished,
        "seed {seed}: client did not finish within {MAX_STEPS} steps"
    );

    let shared = state.borrow();
    assert_eq!(
        shared.acked, TOTAL,
        "seed {seed}: not every frame was acknowledged"
    );

    let mut seen = vec![false; TOTAL as usize];
    let mut received_total = 0usize;
    for connection in &shared.server_log {
        for pair in connection.windows(2) {
            assert_eq!(
                pair[1],
                pair[0] + 1,
                "seed {seed}: gap/reorder inside one connection: {connection:?}"
            );
        }
        for &frame in connection {
            assert!(
                (frame as usize) < TOTAL as usize,
                "seed {seed}: server received an out-of-range frame {frame}"
            );
            seen[frame as usize] = true;
            received_total += 1;
        }
    }
    assert!(
        seen.iter().all(|delivered| *delivered),
        "seed {seed}: some frames never reached the server"
    );
    assert!(
        received_total <= TOTAL as usize + shared.server_log.len(),
        "seed {seed}: {received_total} receives over {} connections exceeds one resend per reconnect",
        shared.server_log.len()
    );
}
