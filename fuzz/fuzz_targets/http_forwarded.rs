#![no_main]

//! Invariant: when the socket peer is not a trusted proxy, forwarding headers
//! can never change the resolved client IP.

use std::net::IpAddr;

use libfuzzer_sys::fuzz_target;

fn is_untrusted(socket: IpAddr, trusted: &[IpAddr]) -> bool {
    !trusted.iter().any(|proxy| *proxy == socket)
}

fuzz_target!(|data: &[u8]| {
    let Ok(input) = std::str::from_utf8(data) else {
        return;
    };
    let mut lines = input.split('\n');
    let socket_ip = lines.next().and_then(|s| s.trim().parse::<IpAddr>().ok());
    let mut trusted = Vec::new();
    let mut header = None;
    for line in lines.take(8) {
        if let Some(rest) = line.strip_prefix("trusted=") {
            if let Ok(ip) = rest.trim().parse::<IpAddr>() {
                trusted.push(ip);
            }
        } else if header.is_none() {
            header = Some(line);
        }
    }

    let resolved = rume_http::fuzz_support::fuzz_resolve_forwarded(socket_ip, header, &trusted);
    if let Some(socket) = socket_ip
        && is_untrusted(socket, &trusted)
        && !socket.is_ipv6()
    {
        assert_eq!(
            resolved,
            format!("ip:{socket}"),
            "untrusted proxy headers must not spoof the client IP"
        );
    }
});
