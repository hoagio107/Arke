// Copyright (C) 2026 hoagio107 (Arke Fork)
// SPDX-License-Identifier: AGPL-3.0-only
// Additional terms under section 7 of the license: see NOTICE.

//! Pure-Rust local-network (LAN) SMB host discovery via WS-Discovery (Windows 10/11) and mDNS
//! (`_smb._tcp.local.` for NAS, macOS, and Linux Samba servers).
//!
//! Runs strictly on demand on a background thread (never at startup, zero third-party crates).
//! Respects an [`AtomicBool`] cancellation flag with short socket read timeouts so closing the
//! Network page stops the scan immediately.

use std::collections::{HashMap, HashSet};
use std::net::{IpAddr, Ipv4Addr, SocketAddr, UdpSocket};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

static WSD_PROBE_SEQ: AtomicU64 = AtomicU64::new(0);

/// How a LAN host was discovered.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DiscoverySource {
    /// Windows WS-Discovery (`239.255.255.250:3702`, replaces legacy SMBv1 Computer Browser).
    WsDiscovery,
    /// Multicast DNS (`224.0.0.251:5353`, `_smb._tcp.local.` — Synology/QNAP/macOS/Samba).
    Mdns,
}

/// One computer or NAS discovered on the local network.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LanHost {
    /// Display / NetBIOS / mDNS hostname (e.g. `DESKTOP-STUDIO`, `Synology-NAS`).
    pub name: String,
    /// IPv4 address observed on the LAN (e.g. `192.168.1.42`).
    pub address: String,
    /// Protocol that advertised this host.
    pub source: DiscoverySource,
}

impl LanHost {
    /// UNC server path (`\\host`) suitable for Arke's share browser.
    #[must_use]
    pub fn smb_path(&self) -> PathBuf {
        let target = if self.name.is_empty() {
            self.address.as_str()
        } else {
            self.name.as_str()
        };
        if cfg!(windows) {
            PathBuf::from(format!(r"\\{target}"))
        } else {
            PathBuf::from(format!("smb://{target}"))
        }
    }
}

/// Scans the local network concurrently with WS-Discovery and mDNS until `timeout` elapses or
/// `cancel` is set. Returns deduplicated hosts sorted naturally by name.
#[must_use]
pub fn discover(timeout: Duration, cancel: &AtomicBool) -> Vec<LanHost> {
    let local_name = local_computer_name();
    let mut raw: Vec<LanHost> = std::thread::scope(|scope| {
        let ws = scope.spawn(|| probe_ws_discovery(timeout, cancel));
        let mdns = scope.spawn(|| probe_mdns_smb(timeout, cancel));
        let mut all = ws.join().unwrap_or_default();
        all.extend(mdns.join().unwrap_or_default());
        all
    });
    dedup_and_sort(&mut raw, local_name.as_deref());
    raw
}

fn local_computer_name() -> Option<String> {
    std::env::var("COMPUTERNAME")
        .or_else(|_| std::env::var("HOSTNAME"))
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
}

fn strip_suffix_ascii_icase<'a>(s: &'a str, suffix: &str) -> Option<&'a str> {
    if s.len() < suffix.len() {
        return None;
    }
    let split = s.len() - suffix.len();
    s.is_char_boundary(split)
        .then(|| s.split_at(split))
        .filter(|(_, tail)| tail.eq_ignore_ascii_case(suffix))
        .map(|(head, _)| head)
}

/// Validates and trims a discovered hostname so crafted LAN packets cannot inject UNC path
/// separators, traversal segments, credentials (`@`), or control characters into `\\<host>`.
fn sanitize_hostname(raw: &str) -> Option<String> {
    let trimmed = raw.trim().trim_end_matches('.');
    let without_local = strip_suffix_ascii_icase(trimmed, ".local").unwrap_or(trimmed);
    let clean = without_local.trim_end_matches('.');
    if clean.is_empty() || clean.len() > 253 || clean.contains("..") {
        return None;
    }
    if clean.starts_with('-') || clean.ends_with('-') {
        return None;
    }
    if clean
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
    {
        Some(clean.to_owned())
    } else {
        None
    }
}

fn dedup_and_sort(hosts: &mut Vec<LanHost>, local_name: Option<&str>) {
    let mut by_addr: HashMap<String, LanHost> = HashMap::new();
    let mut name_to_key: HashMap<String, String> = HashMap::new();
    for host in hosts.drain(..) {
        let clean_name = sanitize_hostname(&host.name).unwrap_or_default();
        if let Some(me) = local_name
            && !clean_name.is_empty()
            && clean_name.eq_ignore_ascii_case(me)
        {
            continue;
        }
        let name_lower = clean_name.to_ascii_lowercase();
        let addr_key = if host.address.is_empty() {
            name_lower.clone()
        } else {
            host.address.clone()
        };
        if addr_key.is_empty() {
            continue;
        }
        // Merge dual-homed hosts (e.g. Wi-Fi + Ethernet) that advertise the same hostname.
        let key = if !name_lower.is_empty()
            && let Some(existing_key) = name_to_key.get(&name_lower)
        {
            existing_key.clone()
        } else {
            addr_key
        };
        let candidate = LanHost {
            name: if clean_name.is_empty() {
                host.address.clone()
            } else {
                clean_name
            },
            address: host.address,
            source: host.source,
        };
        let resolved_name_lower = candidate.name.to_ascii_lowercase();
        let is_ip_literal = candidate.name == candidate.address;
        by_addr
            .entry(key.clone())
            .and_modify(|existing| {
                // Prefer a real hostname over an IP literal if a second reply supplies one.
                if existing.name == existing.address && !is_ip_literal {
                    existing.name.clone_from(&candidate.name);
                }
            })
            .or_insert(candidate);
        if !is_ip_literal && !resolved_name_lower.is_empty() {
            name_to_key.entry(resolved_name_lower).or_insert(key);
        }
    }
    hosts.extend(by_addr.into_values());
    hosts.sort_by(|a, b| {
        crate::sort::natural_cmp(&a.name.to_lowercase(), &b.name.to_lowercase())
            .then_with(|| a.address.cmp(&b.address))
    });
}

// ───────────────────────── WS-Discovery (Windows LAN) ─────────────────────────

const WSD_ADDR: SocketAddr = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(239, 255, 255, 250)), 3702);

fn build_wsd_probe(msg_id: &str) -> String {
    format!(
        r#"<?xml version="1.0" encoding="utf-8"?>
<soap:Envelope xmlns:soap="http://www.w3.org/2003/05/soap-envelope"
               xmlns:wsa="http://schemas.xmlsoap.org/ws/2004/08/addressing"
               xmlns:wsd="http://schemas.xmlsoap.org/ws/2005/04/discovery"
               xmlns:wsdp="http://schemas.xmlsoap.org/ws/2006/02/devprof">
  <soap:Header>
    <wsa:To>urn:schemas-xmlsoap-org:ws:2005:04:discovery</wsa:To>
    <wsa:Action>http://schemas.xmlsoap.org/ws/2005/04/discovery/Probe</wsa:Action>
    <wsa:MessageID>urn:uuid:{msg_id}</wsa:MessageID>
  </soap:Header>
  <soap:Body>
    <wsd:Probe>
      <wsd:Types>wsdp:Device</wsd:Types>
    </wsd:Probe>
  </soap:Body>
</soap:Envelope>"#
    )
}

fn next_wsd_message_id() -> String {
    let seq = WSD_PROBE_SEQ.fetch_add(1, Ordering::Relaxed);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let low48 = ((nanos as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15) ^ seq) & 0xffff_ffff_ffff;
    let mid16 = ((seq >> 16) ^ (nanos as u64 >> 32)) as u16;
    format!(
        "{:08x}-{mid16:04x}-4000-8000-{low48:012x}",
        std::process::id()
    )
}

fn probe_ws_discovery(timeout: Duration, cancel: &AtomicBool) -> Vec<LanHost> {
    let Ok(sock) = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)) else {
        return Vec::new();
    };
    let _ = sock.set_multicast_ttl_v4(2);
    let _ = sock.set_read_timeout(Some(Duration::from_millis(120)));

    let id = next_wsd_message_id();
    let payload = build_wsd_probe(&id);
    if sock.send_to(payload.as_bytes(), WSD_ADDR).is_err() {
        return Vec::new();
    }

    let deadline = Instant::now() + timeout;
    let mut buf = vec![0u8; 8192];
    let mut found = Vec::new();
    while !cancel.load(Ordering::Relaxed) && Instant::now() < deadline {
        match sock.recv_from(&mut buf) {
            Ok((n, from)) => {
                if let Ok(xml) = std::str::from_utf8(&buf[..n])
                    && let Some(host) = parse_wsd_response(xml, from.ip())
                {
                    found.push(host);
                }
            }
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) => {}
            Err(_) => break,
        }
    }
    found
}

/// Extracts a [`LanHost`] from a WS-Discovery `ProbeMatches` SOAP payload.
#[must_use]
pub fn parse_wsd_response(xml: &str, sender: IpAddr) -> Option<LanHost> {
    if !xml.contains("ProbeMatch") && !xml.contains("Hello") {
        return None;
    }
    // Windows Function Discovery Provider Host embeds `<pub:Computer>PCNAME/Workgroup:WORKGROUP</pub:Computer>`.
    let computer = extract_local_tag(xml, "Computer")
        .and_then(|raw| raw.split(['/', '\\']).next())
        .and_then(sanitize_hostname);
    // Fallback: hostname inside `<XAddrs>http://HOST:5357/...</XAddrs>` if not an IP literal.
    let xaddr_host = extract_local_tag(xml, "XAddrs").and_then(|raw| {
        for token in raw.split_whitespace() {
            if let Some(rest) = token
                .strip_prefix("http://")
                .or_else(|| token.strip_prefix("https://"))
            {
                let authority = rest.split('/').next().unwrap_or_default();
                let host = if let Some(v6) = authority.strip_prefix('[') {
                    v6.split(']').next().unwrap_or_default()
                } else {
                    authority.split(':').next().unwrap_or_default()
                };
                if !host.is_empty()
                    && host.parse::<IpAddr>().is_err()
                    && let Some(clean) = sanitize_hostname(host)
                {
                    return Some(clean);
                }
            }
        }
        None
    });
    let address = sender.to_string();
    let name = computer.or(xaddr_host).unwrap_or_else(|| address.clone());
    Some(LanHost {
        name,
        address,
        source: DiscoverySource::WsDiscovery,
    })
}

/// Extracts the inner text of the first XML tag whose local name (ignoring any `ns:` prefix) equals
/// `local_name`.
fn extract_local_tag<'a>(xml: &'a str, local_name: &str) -> Option<&'a str> {
    let bytes = xml.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        let Some(lt_rel) = xml[i..].find('<') else {
            break;
        };
        let start = i + lt_rel + 1;
        let Some(gt_rel) = xml[start..].find('>') else {
            break;
        };
        let header = xml[start..start + gt_rel].trim();
        let after_open = start + gt_rel + 1;
        if !header.starts_with('/')
            && !header.starts_with('?')
            && !header.starts_with('!')
            && !header.ends_with('/')
        {
            let full_name = header.split_whitespace().next().unwrap_or_default();
            let local = full_name.rsplit(':').next().unwrap_or(full_name);
            if local.eq_ignore_ascii_case(local_name) {
                let close = format!("</{full_name}>");
                if let Some(end_rel) = xml[after_open..].find(&close) {
                    return Some(xml[after_open..after_open + end_rel].trim());
                }
            }
        }
        i = after_open;
    }
    None
}

// ───────────────────────── mDNS `_smb._tcp.local.` ─────────────────────────

const MDNS_ADDR: SocketAddr = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(224, 0, 0, 251)), 5353);

/// Encodes a standard mDNS PTR query for `_smb._tcp.local.`.
#[must_use]
pub fn build_mdns_smb_query() -> Vec<u8> {
    let mut pkt = Vec::with_capacity(64);
    // Header: ID=0, Flags=0 (standard query), QDCOUNT=1, AN=0, NS=0, AR=0.
    pkt.extend_from_slice(&[0, 0, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0]);
    for label in ["_smb", "_tcp", "local"] {
        pkt.push(label.len() as u8);
        pkt.extend_from_slice(label.as_bytes());
    }
    pkt.push(0); // root label
    pkt.extend_from_slice(&12u16.to_be_bytes()); // QTYPE = PTR
    // QCLASS = IN (1) with unicast-response bit (0x8000) so devices reply directly to our ephemeral port.
    pkt.extend_from_slice(&0x8001u16.to_be_bytes());
    pkt
}

fn probe_mdns_smb(timeout: Duration, cancel: &AtomicBool) -> Vec<LanHost> {
    let Ok(sock) = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)) else {
        return Vec::new();
    };
    let _ = sock.set_multicast_ttl_v4(255);
    let _ = sock.set_read_timeout(Some(Duration::from_millis(120)));

    let query = build_mdns_smb_query();
    if sock.send_to(&query, MDNS_ADDR).is_err() {
        return Vec::new();
    }

    let deadline = Instant::now() + timeout;
    let mut buf = vec![0u8; 4096];
    let mut found = Vec::new();
    while !cancel.load(Ordering::Relaxed) && Instant::now() < deadline {
        match sock.recv_from(&mut buf) {
            Ok((n, from)) => {
                found.extend(parse_mdns_response(&buf[..n], from.ip()));
            }
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) => {}
            Err(_) => break,
        }
    }
    found
}

/// Parses an mDNS DNS packet for `_smb._tcp.local.` PTR, SRV, and A records.
#[must_use]
pub fn parse_mdns_response(pkt: &[u8], sender: IpAddr) -> Vec<LanHost> {
    if pkt.len() < 12 {
        return Vec::new();
    }
    let flags = u16::from_be_bytes([pkt[2], pkt[3]]);
    // QR bit (0x8000) must be set for responses.
    if flags & 0x8000 == 0 {
        return Vec::new();
    }
    let questions = u16::from_be_bytes([pkt[4], pkt[5]]) as usize;
    let answers = u16::from_be_bytes([pkt[6], pkt[7]]) as usize;
    let authorities = u16::from_be_bytes([pkt[8], pkt[9]]) as usize;
    let additionals = u16::from_be_bytes([pkt[10], pkt[11]]) as usize;

    let mut pos = 12usize;
    for _ in 0..questions {
        let Some((_, next)) = decode_dns_name(pkt, pos) else {
            return Vec::new();
        };
        if next + 4 > pkt.len() {
            return Vec::new();
        }
        pos = next + 4;
    }

    let mut ptr_instances: Vec<String> = Vec::new();
    let mut srv_targets: Vec<String> = Vec::new();
    let mut a_records: HashMap<String, Ipv4Addr> = HashMap::new();

    for _ in 0..(answers + authorities + additionals) {
        let Some((name, next)) = decode_dns_name(pkt, pos) else {
            break;
        };
        if next + 10 > pkt.len() {
            break;
        }
        let rtype = u16::from_be_bytes([pkt[next], pkt[next + 1]]);
        let rdlen = u16::from_be_bytes([pkt[next + 8], pkt[next + 9]]) as usize;
        let rdata_start = next + 10;
        let rdata_end = rdata_start + rdlen;
        if rdata_end > pkt.len() {
            break;
        }
        match rtype {
            // PTR
            12 if name.eq_ignore_ascii_case("_smb._tcp.local") => {
                if let Some((instance, _)) = decode_dns_name(pkt, rdata_start) {
                    let short = strip_suffix_ascii_icase(&instance, "._smb._tcp.local")
                        .unwrap_or(&instance);
                    if let Some(clean) = sanitize_hostname(short) {
                        ptr_instances.push(clean);
                    }
                }
            }
            // SRV (priority:2, weight:2, port:2, target:name) — only accept SMB service records
            33 if rdlen > 6 && strip_suffix_ascii_icase(&name, "._smb._tcp.local").is_some() => {
                if let Some((target, _)) = decode_dns_name(pkt, rdata_start + 6)
                    && let Some(clean) = sanitize_hostname(&target)
                {
                    srv_targets.push(clean);
                }
            }
            // A (IPv4)
            1 if rdlen == 4 => {
                let ip = Ipv4Addr::new(
                    pkt[rdata_start],
                    pkt[rdata_start + 1],
                    pkt[rdata_start + 2],
                    pkt[rdata_start + 3],
                );
                let clean = strip_suffix_ascii_icase(&name, ".local")
                    .unwrap_or(&name)
                    .to_ascii_lowercase();
                a_records.insert(clean, ip);
            }
            _ => {}
        }
        pos = rdata_end;
    }

    let names = if srv_targets.is_empty() {
        ptr_instances
    } else {
        srv_targets
    };
    names
        .into_iter()
        .map(|name| {
            let addr = a_records
                .get(&name.to_ascii_lowercase())
                .map_or_else(|| sender.to_string(), ToString::to_string);
            LanHost {
                name,
                address: addr,
                source: DiscoverySource::Mdns,
            }
        })
        .collect()
}

/// Decodes a RFC 1035 DNS name with compression pointer support (rejects reserved label bits,
/// cycles via visited offsets, and names exceeding 255 octets).
fn decode_dns_name(pkt: &[u8], start: usize) -> Option<(String, usize)> {
    const MAX_DNS_NAME_LEN: usize = 255;
    let mut labels: Vec<String> = Vec::new();
    let mut visited: HashSet<usize> = HashSet::new();
    let mut pos = start;
    let mut next_after = None;
    let mut total_len = 0usize;
    let mut jumps = 0u8;
    loop {
        if !visited.insert(pos) {
            return None;
        }
        let len = *pkt.get(pos)?;
        if len == 0 {
            let end = next_after.unwrap_or(pos + 1);
            return Some((labels.join("."), end));
        }
        match len & 0xC0 {
            0xC0 => {
                let b2 = *pkt.get(pos + 1)?;
                let ptr = ((usize::from(len & 0x3F)) << 8) | usize::from(b2);
                if next_after.is_none() {
                    next_after = Some(pos + 2);
                }
                jumps += 1;
                if jumps > 16 || ptr >= pkt.len() {
                    return None;
                }
                pos = ptr;
            }
            0x00 => {
                let label_len = usize::from(len);
                total_len = total_len.saturating_add(label_len + 1);
                if total_len > MAX_DNS_NAME_LEN {
                    return None;
                }
                let label_end = pos + 1 + label_len;
                let slice = pkt.get(pos + 1..label_end)?;
                labels.push(String::from_utf8_lossy(slice).into_owned());
                pos = label_end;
            }
            // Reserved DNS label types (0x40 / 0x80).
            _ => return None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_ws_discovery_probe_match_xml() {
        let xml = r#"<s:Envelope xmlns:s="http://www.w3.org/2003/05/soap-envelope"
            xmlns:d="http://schemas.xmlsoap.org/ws/2005/04/discovery"
            xmlns:pub="http://schemas.microsoft.com/windows/pub/2005/07">
          <s:Body><d:ProbeMatches><d:ProbeMatch>
            <d:XAddrs>http://192.168.1.50:5357/uuid</d:XAddrs>
            <pub:Computer>STUDIO-NAS/Workgroup:WORKGROUP</pub:Computer>
          </d:ProbeMatch></d:ProbeMatches></s:Body>
        </s:Envelope>"#;
        let host = parse_wsd_response(xml, IpAddr::V4(Ipv4Addr::new(192, 168, 1, 50))).unwrap();
        assert_eq!(host.name, "STUDIO-NAS");
        assert_eq!(host.address, "192.168.1.50");
        assert_eq!(host.source, DiscoverySource::WsDiscovery);
        if cfg!(windows) {
            assert_eq!(host.smb_path(), PathBuf::from(r"\\STUDIO-NAS"));
        }
    }

    #[test]
    fn builds_and_parses_mdns_smb_response_with_a_record() {
        let q = build_mdns_smb_query();
        assert_eq!(q[5], 1); // 1 question

        // Construct a synthetic mDNS response with 1 PTR + 1 SRV + 1 A record.
        let mut pkt = vec![
            0x00, 0x00, 0x84, 0x00, // QR=1, AA=1
            0x00, 0x00, // QD=0
            0x00, 0x01, // AN=1 (PTR)
            0x00, 0x00, // NS=0
            0x00, 0x02, // AR=2 (SRV + A)
        ];
        // PTR: _smb._tcp.local -> Synology._smb._tcp.local
        for l in ["_smb", "_tcp", "local"] {
            pkt.push(l.len() as u8);
            pkt.extend_from_slice(l.as_bytes());
        }
        pkt.push(0);
        pkt.extend_from_slice(&12u16.to_be_bytes());
        pkt.extend_from_slice(&1u16.to_be_bytes());
        pkt.extend_from_slice(&120u32.to_be_bytes());
        let mut rdata = Vec::new();
        for l in ["Synology", "_smb", "_tcp", "local"] {
            rdata.push(l.len() as u8);
            rdata.extend_from_slice(l.as_bytes());
        }
        rdata.push(0);
        pkt.extend_from_slice(&(rdata.len() as u16).to_be_bytes());
        pkt.extend_from_slice(&rdata);

        // SRV: Synology._smb._tcp.local -> nas-box.local:445
        pkt.extend_from_slice(&rdata);
        pkt.extend_from_slice(&33u16.to_be_bytes());
        pkt.extend_from_slice(&1u16.to_be_bytes());
        pkt.extend_from_slice(&120u32.to_be_bytes());
        let mut srv_data = vec![0, 0, 0, 0, 0x01, 0xBD]; // port 445
        for l in ["nas-box", "local"] {
            srv_data.push(l.len() as u8);
            srv_data.extend_from_slice(l.as_bytes());
        }
        srv_data.push(0);
        pkt.extend_from_slice(&(srv_data.len() as u16).to_be_bytes());
        pkt.extend_from_slice(&srv_data);

        // A: nas-box.local -> 192.168.1.99
        for l in ["nas-box", "local"] {
            pkt.push(l.len() as u8);
            pkt.extend_from_slice(l.as_bytes());
        }
        pkt.push(0);
        pkt.extend_from_slice(&1u16.to_be_bytes());
        pkt.extend_from_slice(&1u16.to_be_bytes());
        pkt.extend_from_slice(&120u32.to_be_bytes());
        pkt.extend_from_slice(&4u16.to_be_bytes());
        pkt.extend_from_slice(&[192, 168, 1, 99]);

        let hosts = parse_mdns_response(&pkt, IpAddr::V4(Ipv4Addr::new(192, 168, 1, 99)));
        assert_eq!(hosts.len(), 1);
        assert_eq!(hosts[0].name, "nas-box");
        assert_eq!(hosts[0].address, "192.168.1.99");
        assert_eq!(hosts[0].source, DiscoverySource::Mdns);
    }

    #[test]
    fn dedup_prefers_hostname_and_skips_local_pc() {
        let mut hosts = vec![
            LanHost {
                name: "192.168.1.10".into(),
                address: "192.168.1.10".into(),
                source: DiscoverySource::WsDiscovery,
            },
            LanHost {
                name: "OFFICE-NAS.local".into(),
                address: "192.168.1.10".into(),
                source: DiscoverySource::Mdns,
            },
            LanHost {
                name: "MY-PC".into(),
                address: "192.168.1.5".into(),
                source: DiscoverySource::WsDiscovery,
            },
        ];
        dedup_and_sort(&mut hosts, Some("my-pc"));
        assert_eq!(hosts.len(), 1);
        assert_eq!(hosts[0].name, "OFFICE-NAS");
        assert_eq!(hosts[0].address, "192.168.1.10");
    }

    #[test]
    fn hardens_wsd_ids_dns_parsing_hostname_sanitization_and_dual_homed_dedup() {
        assert_ne!(next_wsd_message_id(), next_wsd_message_id());

        // Reserved label bits (0x40 / 0x80) and pointer loops must return None.
        assert!(decode_dns_name(&[0x40, 0x00], 0).is_none());
        assert!(decode_dns_name(&[0x80, 0x00], 0).is_none());
        assert!(decode_dns_name(&[0xC0, 0x00], 0).is_none());

        // Malicious hostnames are sanitized/rejected.
        assert!(sanitize_hostname("evil\\..\\share").is_none());
        assert!(sanitize_hostname("user@evil.local").is_none());
        assert!(sanitize_hostname("a..b").is_none());
        assert_eq!(sanitize_hostname("NAS-01.LOCAL."), Some("NAS-01".into()));

        // Dual-homed host advertising the same name on two IPs collapses to one entry.
        let mut dual = vec![
            LanHost {
                name: "SYNOLOGY.LOCAL".into(),
                address: "192.168.1.20".into(),
                source: DiscoverySource::Mdns,
            },
            LanHost {
                name: "synology".into(),
                address: "192.168.1.21".into(),
                source: DiscoverySource::WsDiscovery,
            },
        ];
        dedup_and_sort(&mut dual, None);
        assert_eq!(dual.len(), 1);
    }
}
