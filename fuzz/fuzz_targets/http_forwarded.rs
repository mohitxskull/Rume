#![no_main]

use std::net::IpAddr;

use libfuzzer_sys::fuzz_target;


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
    rume_http::fuzz_support::fuzz_resolve_forwarded(socket_ip, header, &trusted);
});
