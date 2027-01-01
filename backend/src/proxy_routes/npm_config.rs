//! Bounded reader for rendered Nginx Proxy Manager proxy-host files.
use rustix::fs::{self as rfs, AtFlags, Dir, FileType, Mode, OFlags};
use std::os::unix::fs::MetadataExt;
use std::{
    collections::HashMap,
    fs::{self, File, OpenOptions},
    io::Read,
    os::unix::fs::OpenOptionsExt,
    path::Path,
};

const MAX_ENTRIES: usize = 4_000;
const MAX_CANDIDATES: usize = 2_000;
const MAX_FILE: u64 = 256 * 1024;
const MAX_TOTAL: u64 = 4 * 1024 * 1024;

#[derive(Debug)]
pub(super) struct Record {
    pub id: String,
    pub domains: Vec<String>,
    pub scheme: String,
    pub host: String,
    pub port: u16,
}
#[derive(Debug)]
pub(super) struct Scan {
    pub records: Vec<Record>,
    pub seen: usize,
    pub skipped: usize,
}
#[derive(Debug)]
pub(super) enum Failure {
    Unavailable,
    Invalid,
}

pub(super) fn scan(directory: &str) -> Result<Scan, Failure> {
    let mut options = OpenOptions::new();
    options
        .read(true)
        .custom_flags(libc::O_CLOEXEC | libc::O_DIRECTORY | libc::O_NOFOLLOW);
    let dir = options.open(directory).map_err(|_| Failure::Unavailable)?;
    let initial = dir.metadata().map_err(|_| Failure::Unavailable)?;
    if !initial.is_dir() {
        return Err(Failure::Unavailable);
    }
    let mut reader = Dir::read_from(&dir).map_err(|_| Failure::Unavailable)?;
    let mut all_names = Vec::new();
    while let Some(entry) = reader.read() {
        let entry = entry.map_err(|_| Failure::Unavailable)?;
        let raw_name = entry.file_name().to_bytes();
        if raw_name == b"." || raw_name == b".." {
            continue;
        }
        let name = raw_name.to_vec();
        all_names.push(name);
        if all_names.len() > MAX_ENTRIES {
            return Err(Failure::Invalid);
        }
    }
    let mut names = all_names
        .iter()
        .filter_map(|name| {
            let text = std::str::from_utf8(name).ok()?;
            candidate(text).then(|| text.to_owned())
        })
        .collect::<Vec<_>>();
    if names.len() > MAX_CANDIDATES {
        return Err(Failure::Invalid);
    }
    names.sort_unstable();
    let mut identities = HashMap::new();
    let mut total = 0u64;
    let mut records = Vec::new();
    let mut skipped = 0;
    for name in &names {
        let before =
            rfs::statat(&dir, name, AtFlags::SYMLINK_NOFOLLOW).map_err(|_| Failure::Unavailable)?;
        if FileType::from_raw_mode(before.st_mode) != FileType::RegularFile {
            return Err(Failure::Unavailable);
        }
        if before.st_size < 0
            || before.st_size as u64 > MAX_FILE
            || total.saturating_add(before.st_size as u64) > MAX_TOTAL
        {
            return Err(Failure::Invalid);
        }
        let opened = rfs::openat(
            &dir,
            name,
            OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NONBLOCK,
            Mode::empty(),
        )
        .map_err(|_| Failure::Unavailable)?;
        let mut file = File::from(opened);
        let descriptor_before = file.metadata().map_err(|_| Failure::Unavailable)?;
        if !descriptor_before.is_file() || !same_identity_stat(&descriptor_before, &before) {
            return Err(Failure::Unavailable);
        }
        let mut bytes = Vec::with_capacity(before.st_size as usize);
        let remaining = MAX_TOTAL.saturating_sub(total);
        file.by_ref()
            .take(MAX_FILE.min(remaining) + 1)
            .read_to_end(&mut bytes)
            .map_err(|_| Failure::Unavailable)?;
        if bytes.len() as u64 > MAX_FILE || total.saturating_add(bytes.len() as u64) > MAX_TOTAL {
            return Err(Failure::Invalid);
        }
        total += bytes.len() as u64;
        let after = file.metadata().map_err(|_| Failure::Unavailable)?;
        if !same_metadata(&descriptor_before, &after) || bytes.len() as u64 != after.len() {
            return Err(Failure::Unavailable);
        }
        identities.insert(
            name.clone(),
            (
                after.dev(),
                after.ino(),
                after.len(),
                after.mtime(),
                after.mtime_nsec(),
            ),
        );
        let Ok(text) = std::str::from_utf8(&bytes) else {
            skipped += 1;
            continue;
        };
        if let Some(record) = parse(name, text) {
            records.push(record);
        } else {
            skipped += 1;
        }
    }
    // Revalidate every candidate after the full pass, so a later read cannot hide an earlier rewrite.
    for (name, identity) in &identities {
        let current =
            rfs::statat(&dir, name, AtFlags::SYMLINK_NOFOLLOW).map_err(|_| Failure::Unavailable)?;
        if FileType::from_raw_mode(current.st_mode) != FileType::RegularFile
            || (
                current.st_dev,
                current.st_ino,
                current.st_size as u64,
                current.st_mtime,
                current.st_mtime_nsec as i64,
            ) != *identity
        {
            return Err(Failure::Unavailable);
        }
    }
    let mut final_reader = Dir::read_from(&dir).map_err(|_| Failure::Unavailable)?;
    let mut final_names = Vec::new();
    while let Some(entry) = final_reader.read() {
        let entry = entry.map_err(|_| Failure::Unavailable)?;
        let name = entry.file_name().to_bytes();
        if name != b"." && name != b".." {
            final_names.push(name.to_vec());
        }
        if final_names.len() > MAX_ENTRIES {
            return Err(Failure::Invalid);
        }
    }
    final_names.sort_unstable();
    all_names.sort_unstable();
    if final_names != all_names {
        return Err(Failure::Unavailable);
    }
    let final_meta = dir.metadata().map_err(|_| Failure::Unavailable)?;
    let path_meta = fs::symlink_metadata(Path::new(directory)).map_err(|_| Failure::Unavailable)?;
    if !same_metadata(&initial, &final_meta) || !same_metadata(&final_meta, &path_meta) {
        return Err(Failure::Unavailable);
    }
    Ok(Scan {
        records,
        seen: names.len(),
        skipped,
    })
}

fn same_identity_stat(meta: &std::fs::Metadata, stat: &rfs::Stat) -> bool {
    use std::os::unix::fs::MetadataExt;
    meta.dev() == stat.st_dev && meta.ino() == stat.st_ino && meta.len() == stat.st_size as u64
}
fn same_metadata(a: &std::fs::Metadata, b: &std::fs::Metadata) -> bool {
    use std::os::unix::fs::MetadataExt;
    a.dev() == b.dev()
        && a.ino() == b.ino()
        && a.len() == b.len()
        && a.mtime() == b.mtime()
        && a.mtime_nsec() == b.mtime_nsec()
}
fn candidate(name: &str) -> bool {
    let Some(stem) = name.strip_suffix(".conf") else {
        return false;
    };
    !stem.is_empty()
        && stem.len() <= 18
        && stem.bytes().all(|byte| byte.is_ascii_digit())
        && !stem.starts_with('0')
}

#[derive(Debug)]
enum Token {
    Word(String),
    Semi,
    Open,
    Close,
}
fn tokenize(input: &str) -> Option<Vec<Token>> {
    let mut tokens = Vec::new();
    let mut word = String::new();
    let mut quote = None;
    let mut active = false;
    let mut chars = input.chars().peekable();
    while let Some(ch) = chars.next() {
        if let Some(q) = quote {
            if ch == q {
                quote = None;
            } else if ch == '\\' {
                word.push(chars.next()?);
            } else {
                word.push(ch);
            }
        } else if ch == '"' || ch == '\'' {
            quote = Some(ch);
            active = true;
        } else if ch == '#' {
            if active {
                tokens.push(Token::Word(std::mem::take(&mut word)));
                active = false;
            }
            while chars.next().is_some_and(|c| c != '\n') {}
        } else if ch.is_whitespace() {
            if active {
                tokens.push(Token::Word(std::mem::take(&mut word)));
                active = false;
            }
        } else if matches!(ch, ';' | '{' | '}') {
            if active {
                tokens.push(Token::Word(std::mem::take(&mut word)));
                active = false;
            }
            tokens.push(match ch {
                ';' => Token::Semi,
                '{' => Token::Open,
                _ => Token::Close,
            });
        } else {
            word.push(ch);
            active = true;
        }
    }
    if quote.is_some() {
        return None;
    }
    if active {
        tokens.push(Token::Word(word));
    }
    Some(tokens)
}
#[derive(Debug)]
enum Node {
    Directive(Vec<String>),
    Block(Vec<String>, Vec<Node>),
}
fn parse_nodes(
    tokens: &[Token],
    index: &mut usize,
    depth: usize,
    nested: bool,
) -> Option<Vec<Node>> {
    if depth > 32 {
        return None;
    }
    let mut nodes = Vec::new();
    let mut words = Vec::new();
    while let Some(token) = tokens.get(*index) {
        *index += 1;
        match token {
            Token::Word(value) => words.push(value.clone()),
            Token::Semi => {
                if words.is_empty() {
                    return None;
                }
                nodes.push(Node::Directive(std::mem::take(&mut words)));
            }
            Token::Open => {
                if words.is_empty() {
                    return None;
                }
                let head = std::mem::take(&mut words);
                let children = parse_nodes(tokens, index, depth + 1, true)?;
                nodes.push(Node::Block(head, children));
            }
            Token::Close => {
                if !nested || !words.is_empty() {
                    return None;
                }
                return Some(nodes);
            }
        }
    }
    if nested || !words.is_empty() {
        None
    } else {
        Some(nodes)
    }
}
fn parse(name: &str, input: &str) -> Option<Record> {
    let tokens = tokenize(input)?;
    let mut index = 0;
    let nodes = parse_nodes(&tokens, &mut index, 0, false)?;
    let mut servers = Vec::new();
    let mut map_outputs = HashMap::new();
    for node in &nodes {
        match node {
            Node::Block(head, children) if head.as_slice() == ["server"] => servers.push(children),
            Node::Block(head, children) if head.first().is_some_and(|word| word == "map") => {
                if !matches!(head.as_slice(), [map, scheme, output] if map == "map" && scheme == "$scheme" && matches!(output.as_str(), "$hsts_header" | "$hsts_header_plain" | "$hsts_header_subdomains"))
                {
                    return None;
                }
                if map_outputs.insert(head[2].clone(), ()).is_some()
                    || children.len() != 1
                    || !matches!(&children[0], Node::Directive(args) if args.first().is_some_and(|key| key == "https"))
                {
                    return None;
                }
            }
            _ => return None,
        }
    }
    if servers.len() != 1 {
        return None;
    }
    let body = servers[0];
    let mut domains: Option<Vec<String>> = None;
    let mut scheme = None;
    let mut host = None;
    let mut port = None;
    let mut root_count = 0;
    for node in body {
        match node {
            Node::Directive(args) => match args.first().map(String::as_str) {
                Some("server_name") if domains.is_none() && args.len() > 1 => {
                    if args[1..]
                        .iter()
                        .any(|v| v.contains('$') || v == "_" || v.contains('*'))
                    {
                        return None;
                    }
                    domains = Some(args[1..].to_vec());
                }
                Some("set") if args.len() == 3 => match args[1].as_str() {
                    "$forward_scheme" if scheme.is_none() => scheme = Some(args[2].clone()),
                    "$server" if host.is_none() => host = Some(args[2].clone()),
                    "$port" if port.is_none() => port = Some(args[2].clone()),
                    "$trust_forwarded_proto" if matches!(args[2].as_str(), "T" | "F") => {}
                    _ => return None,
                },
                Some("include") if args.len() == 2 && stock_server_include(&args[1]) => {}
                Some("include") | Some("proxy_pass") | Some("return") | Some("rewrite")
                | Some("if") | Some("try_files") => return None,
                Some(
                    "listen"
                    | "access_log"
                    | "error_log"
                    | "proxy_set_header"
                    | "proxy_http_version"
                    | "add_header"
                    | "auth_basic"
                    | "auth_basic_user_file"
                    | "deny"
                    | "allow"
                    | "satisfy"
                    | "ssl_certificate"
                    | "ssl_certificate_key"
                    | "http2",
                ) => {}
                _ => return None,
            },
            Node::Block(head, children) if head.first().is_some_and(|word| word == "location") => {
                if head.len() != 2 || !head[1].starts_with('/') {
                    return None;
                }
                let is_root = head[1] == "/";
                let mut markers = 0;
                for child in children {
                    let Node::Directive(args) = child else {
                        return None;
                    };
                    match args.first().map(String::as_str) {
                        Some("include")
                            if is_root
                                && args.as_slice() == ["include", "conf.d/include/proxy.conf"] =>
                        {
                            markers += 1;
                        }
                        Some(
                            "proxy_set_header"
                            | "proxy_http_version"
                            | "add_header"
                            | "auth_basic"
                            | "auth_basic_user_file"
                            | "deny"
                            | "allow"
                            | "satisfy",
                        ) => {}
                        _ => return None,
                    }
                }
                if is_root {
                    if markers != 1 {
                        return None;
                    }
                    root_count += 1;
                }
            }
            Node::Block(_, _) => return None,
        }
    }
    if root_count != 1 {
        return None;
    }
    let domains = domains?;
    if domains.is_empty() || domains.iter().any(|d| !valid_domain(d)) {
        return None;
    }
    let scheme = scheme?;
    if !matches!(scheme.as_str(), "http" | "https") {
        return None;
    }
    let host = host?;
    if host.contains(['$', '@', '/', '?', '#']) || !valid_host(&host) {
        return None;
    }
    let port = port?;
    if port.is_empty() || !port.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    let port = port.parse::<u16>().ok().filter(|p| *p > 0)?;
    Some(Record {
        id: name.strip_suffix(".conf")?.to_owned(),
        domains,
        scheme,
        host,
        port,
    })
}
fn stock_server_include(path: &str) -> bool {
    matches!(
        path,
        "conf.d/include/assets.conf"
            | "conf.d/include/letsencrypt-acme-challenge.conf"
            | "conf.d/include/ssl-cache.conf"
            | "conf.d/include/ssl-ciphers.conf"
            | "conf.d/include/block-exploits.conf"
            | "conf.d/include/force-ssl.conf"
            | "/data/nginx/custom/server_proxy[.]conf"
    )
}
fn valid_domain(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 253
        && value.split('.').all(|part| {
            !part.is_empty()
                && part.len() <= 63
                && part.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
                && !part.starts_with('-')
                && !part.ends_with('-')
        })
}
fn valid_host(value: &str) -> bool {
    if value.parse::<std::net::IpAddr>().is_ok() {
        return true;
    }
    let unwrapped = value
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(value);
    unwrapped.parse::<std::net::IpAddr>().is_ok() || valid_domain(unwrapped)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rendered(version: &str, upstream: &str) -> String {
        let map = if version == "v2.14.0" {
            "map $scheme $hsts_header { https \"max-age=63072000; includeSubDomains; preload\"; }"
        } else {
            "map $scheme $hsts_header_plain { https \"max-age=63072000; preload\"; } map $scheme $hsts_header_subdomains { https \"max-age=63072000;includeSubDomains; preload\"; }"
        };
        format!(
            r#"{map}
server {{
 set $forward_scheme http;
 set $server "{upstream}";
 set $port 8080;
 set $trust_forwarded_proto "F";
 listen 80;
 server_name one.example.test two.example.test;
 include conf.d/include/assets.conf;
 include conf.d/include/letsencrypt-acme-challenge.conf;
 include conf.d/include/ssl-cache.conf;
 include conf.d/include/ssl-ciphers.conf;
 include conf.d/include/block-exploits.conf;
 include conf.d/include/force-ssl.conf;
 proxy_set_header Authorization "";
 include /data/nginx/custom/server_proxy[.]conf;
 location / {{
  # marker comment
  add_header Strict-Transport-Security $hsts_header_plain always;
  include conf.d/include/proxy.conf;
 }}
}}"#
        )
    }

    #[test]
    fn parse_stock_templates_from_both_supported_versions() {
        for version in ["v2.14.0", "v2.17.1"] {
            let record = parse("12.conf", &rendered(version, "backend.example.test"))
                .expect("stock template should parse");
            assert_eq!(record.id, "12");
            assert_eq!(record.domains, ["one.example.test", "two.example.test"]);
            assert_eq!(record.host, "backend.example.test");
        }
    }

    #[test]
    fn parse_bracketed_ipv6_upstream_and_quoted_comment_semicolon() {
        let input = rendered("v2.17.1", "[2001:db8::5]")
            .replace("# marker comment", "# harmless ; comment");
        assert_eq!(
            parse("7.conf", &input).map(|record| record.host),
            Some("[2001:db8::5]".into())
        );
    }

    #[test]
    fn parse_custom_routing_state_rejected() {
        for suffix in [
            "return 301 https://example.test;",
            "location ~ ^/x { include conf.d/include/proxy.conf; }",
            "location /api { include /data/nginx/custom/http_top.conf; }",
            "location /api { location /api/internal { return 302 https://example.test; } }",
            "include /tmp/unknown.conf;",
            "set $server $dynamic;",
            "set $server second.example.test;",
        ] {
            let input = rendered("v2.17.1", "backend.example.test").replace(
                "include /data/nginx/custom/server_proxy[.]conf;",
                &format!("{suffix}\ninclude /data/nginx/custom/server_proxy[.]conf;"),
            );
            assert!(
                parse("12.conf", &input).is_none(),
                "accepted unsupported directive: {suffix}"
            );
        }
    }
}

#[cfg(test)]
mod scan_tests {
    use super::*;

    #[test]
    fn scan_empty_directory_has_zero_candidates() {
        let directory = tempfile::tempdir().expect("temporary directory");
        let scan =
            scan(directory.path().to_str().expect("UTF-8 path")).expect("empty scan succeeds");
        assert_eq!(scan.seen, 0);
        assert!(scan.records.is_empty());
    }

    #[test]
    fn scan_candidate_symlink_returns_unavailable() {
        use std::os::unix::fs::symlink;
        let directory = tempfile::tempdir().expect("temporary directory");
        let target = directory.path().join("target.conf");
        std::fs::write(&target, "server {}").expect("write target");
        symlink(&target, directory.path().join("1.conf")).expect("create candidate symlink");
        assert!(matches!(
            scan(directory.path().to_str().expect("UTF-8 path")),
            Err(Failure::Unavailable)
        ));
    }
}
