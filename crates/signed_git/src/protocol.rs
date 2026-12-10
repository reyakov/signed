//! Git smart-HTTP wire format: pkt-lines, `info/refs`, upload-pack requests and packfiles.

use std::collections::HashMap;

use anyhow::{Result, bail};
use flate2::{Decompress, FlushDecompress, Status};
use sha1::{Digest, Sha1};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Object {
    Commit(Vec<u8>),
    Tree(Vec<u8>),
    Blob(Vec<u8>),
    Tag(Vec<u8>),
}

impl Object {
    /// The git kind name used in object ids.
    pub fn kind(&self) -> &'static str {
        match self {
            Self::Commit(_) => "commit",
            Self::Tree(_) => "tree",
            Self::Blob(_) => "blob",
            Self::Tag(_) => "tag",
        }
    }

    pub fn data(&self) -> &[u8] {
        match self {
            Self::Commit(data) | Self::Tree(data) | Self::Blob(data) | Self::Tag(data) => data,
        }
    }

    fn with_kind(kind: &str, data: Vec<u8>) -> Result<Self> {
        Ok(match kind {
            "commit" => Self::Commit(data),
            "tree" => Self::Tree(data),
            "blob" => Self::Blob(data),
            "tag" => Self::Tag(data),
            _ => bail!("corrupt packfile: unsupported object type {kind}"),
        })
    }
}

/// A commit header plus its split message.
#[derive(Debug, Clone)]
pub struct Commit {
    pub tree: String,
    pub parents: Vec<String>,
    pub author: String,
    pub author_time: i64,
    pub author_offset: i32,
    pub committer_time: i64,
    pub summary: String,
    pub description: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EntryKind {
    Tree,
    Blob,
    Submodule,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TreeEntry {
    pub name: Vec<u8>,
    pub id: String,
    pub kind: EntryKind,
}

/// The refs a mirror advertises.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Advertisement {
    pub refs: Vec<(String, String)>,
    pub capabilities: Vec<String>,
    /// The ref `HEAD` points at, from `symref=HEAD:<ref>`.
    pub default_branch: Option<String>,
    /// The commit `HEAD` resolves to; `None` for an empty repository.
    pub head: Option<String>,
}

pub const FLUSH: &[u8] = b"0000";

pub fn transport_url(url: &str) -> String {
    let url = url
        .strip_prefix("grasp://")
        .map(|rest| format!("https://{rest}"))
        .unwrap_or_else(|| url.to_owned());
    url.strip_suffix('/').map(str::to_owned).unwrap_or(url)
}

pub fn push_pkt(out: &mut Vec<u8>, line: &[u8]) {
    out.extend_from_slice(format!("{:04x}", line.len() + 4).as_bytes());
    out.extend_from_slice(line);
}

/// Reads the pkt-line at `pos`; `None` marks a flush, a delimiter or the end of `data`.
pub fn read_pkt<'a>(data: &'a [u8], pos: &mut usize) -> Result<Option<&'a [u8]>> {
    let Some(length) = data.get(*pos..*pos + 4) else {
        if *pos == data.len() {
            return Ok(None);
        }
        bail!("truncated pkt-line");
    };

    let length = u16::from_str_radix(
        std::str::from_utf8(length).map_err(|_| anyhow::anyhow!("invalid pkt-line"))?,
        16,
    )
    .map_err(|_| anyhow::anyhow!("invalid pkt-line"))?;
    *pos += 4;
    if length < 4 {
        return Ok(None);
    }

    let end = *pos - 4 + usize::from(length);
    let payload = data
        .get(*pos..end)
        .ok_or_else(|| anyhow::anyhow!("truncated pkt-line"))?;
    *pos = end;
    Ok(Some(payload))
}

pub fn parse_info_refs(body: &[u8]) -> Result<Advertisement> {
    let mut pos = 0;
    if let Some(service) = read_pkt(body, &mut pos)?
        && service.starts_with(b"# service=")
        && read_pkt(body, &mut pos)?.is_some()
    {
        bail!("not a git smart-HTTP mirror");
    }

    let mut advertisement = Advertisement::default();
    while let Some(line) = read_pkt(body, &mut pos)? {
        let line = line.strip_suffix(b"\n").unwrap_or(line);
        if let Some(error) = line.strip_prefix(b"ERR ") {
            bail!("{}", String::from_utf8_lossy(error));
        }

        let line = String::from_utf8_lossy(line).into_owned();
        let Some((id, rest)) = line.split_once(' ') else {
            bail!("not a git smart-HTTP mirror");
        };
        let (name, capabilities) = rest.split_once('\0').unwrap_or((rest, ""));
        if advertisement.refs.is_empty() {
            advertisement.capabilities = capabilities.split(' ').map(str::to_owned).collect();
        }
        advertisement.refs.push((name.to_owned(), id.to_owned()));
    }
    if advertisement.refs.is_empty() {
        bail!("not a git smart-HTTP mirror");
    }

    let id_of = |name: &str| {
        advertisement
            .refs
            .iter()
            .find(|(advertised, _)| advertised == name)
            .map(|(_, id)| id.clone())
    };
    advertisement.default_branch = advertisement
        .capabilities
        .iter()
        .find_map(|capability| capability.strip_prefix("symref=HEAD:"))
        .filter(|reference| advertisement.refs.iter().any(|(name, _)| name == reference))
        .map(str::to_owned);
    advertisement.head = advertisement
        .default_branch
        .as_deref()
        .and_then(id_of)
        .or_else(|| id_of("HEAD"));
    Ok(advertisement)
}

pub fn upload_pack_request(
    wants: &[&str],
    capabilities: &[&str],
    deepen: Option<u32>,
    filter: Option<&str>,
    haves: &[&str],
) -> Vec<u8> {
    let agent = format!("agent=signed/{}", env!("CARGO_PKG_VERSION"));
    let mut out = Vec::new();
    for (index, want) in wants.iter().enumerate() {
        let mut line = format!("want {want}").into_bytes();
        if index == 0 {
            line.push(b' ');
            line.extend_from_slice(capabilities.join(" ").as_bytes());
            line.push(b' ');
            line.extend_from_slice(agent.as_bytes());
        }
        line.push(b'\n');
        push_pkt(&mut out, &line);
    }
    if let Some(deepen) = deepen {
        push_pkt(&mut out, format!("deepen {deepen}\n").as_bytes());
    }
    if let Some(filter) = filter {
        push_pkt(&mut out, format!("filter {filter}\n").as_bytes());
    }
    out.extend_from_slice(FLUSH);
    for have in haves {
        push_pkt(&mut out, format!("have {have}\n").as_bytes());
    }
    push_pkt(&mut out, b"done\n");
    out
}

/// Extracts the packfile from an upload-pack response.
pub fn unpack_upload_pack(body: &[u8], side_band: bool) -> Result<Vec<u8>> {
    let mut pos = 0;
    let mut pack = Vec::new();
    let mut streaming = false;
    loop {
        match read_pkt(body, &mut pos)? {
            // Without side bands the pack is the raw remainder after the flush.
            None if streaming || !side_band || pos == body.len() => break,
            None => {}
            Some(payload) if side_band && matches!(payload.first(), Some(1..=3)) => {
                streaming = true;
                match payload[0] {
                    1 => pack.extend_from_slice(&payload[1..]),
                    3 => bail!(
                        "the mirror failed to serve the pack: {}",
                        String::from_utf8_lossy(&payload[1..])
                    ),
                    _ => {}
                }
            }
            Some(payload) => {
                if let Some(error) = payload.strip_prefix(b"ERR ") {
                    bail!("{}", String::from_utf8_lossy(error));
                }
                let text = payload.strip_suffix(b"\n").unwrap_or(payload);
                if text != b"NAK"
                    && !text.starts_with(b"ACK")
                    && !text.starts_with(b"shallow ")
                    && !text.starts_with(b"unshallow ")
                {
                    bail!(
                        "unexpected upload-pack response: {}",
                        String::from_utf8_lossy(text)
                    );
                }
            }
        }
    }
    if !side_band {
        pack = body[pos..].to_vec();
    }
    Ok(pack)
}

/// Decodes every entry of `pack`; delta bases may come from `store` or from earlier entries.
pub fn parse_pack(pack: &[u8], store: &HashMap<String, Object>) -> Result<Vec<(String, Object)>> {
    let Some(header) = pack.get(..12) else {
        return Ok(Vec::new());
    };
    if &header[..4] != b"PACK" {
        bail!("corrupt packfile: missing signature");
    }
    let version = u32::from_be_bytes(header[4..8].try_into()?);
    if version != 2 && version != 3 {
        bail!("corrupt packfile: unsupported version {version}");
    }

    let count = u32::from_be_bytes(header[8..12].try_into()?) as usize;
    let mut pos = 12;
    let mut starts: Vec<usize> = Vec::with_capacity(count);
    let mut objects: Vec<(String, Object)> = Vec::with_capacity(count);
    for _ in 0..count {
        let start = pos;
        let (kind, size) = take_object_header(pack, &mut pos)?;
        let object = match kind {
            1..=4 => {
                let name = match kind {
                    1 => "commit",
                    2 => "tree",
                    3 => "blob",
                    _ => "tag",
                };
                Object::with_kind(name, inflate(pack, &mut pos, size)?)?
            }
            6 | 7 => {
                let base = if kind == 6 {
                    let distance = take_delta_distance(pack, &mut pos)?;
                    let base_start = start
                        .checked_sub(distance)
                        .ok_or_else(|| anyhow::anyhow!("corrupt packfile: delta base offset"))?;
                    let index = starts
                        .binary_search(&base_start)
                        .map_err(|_| anyhow::anyhow!("corrupt packfile: delta base offset"))?;
                    &objects[index].1
                } else {
                    let base_id = pack
                        .get(pos..pos + 20)
                        .ok_or_else(|| anyhow::anyhow!("corrupt packfile: truncated delta base"))?;
                    let base_id: String =
                        base_id.iter().map(|byte| format!("{byte:02x}")).collect();
                    pos += 20;
                    match store.get(&base_id) {
                        Some(base) => base,
                        None => {
                            &objects
                                .iter()
                                .find(|(id, _)| *id == base_id)
                                .ok_or_else(|| {
                                    anyhow::anyhow!("corrupt packfile: delta base missing")
                                })?
                                .1
                        }
                    }
                };
                let delta = inflate(pack, &mut pos, size)?;
                let data = apply_delta(base.data(), &delta)?;
                Object::with_kind(base.kind(), data)?
            }
            _ => bail!("corrupt packfile: unsupported object type {kind}"),
        };
        starts.push(start);
        objects.push((object_id(object.kind(), object.data()), object));
    }
    Ok(objects)
}

fn take_object_header(pack: &[u8], pos: &mut usize) -> Result<(u8, usize)> {
    let mut byte = take_byte(pack, pos)?;
    let kind = (byte >> 4) & 7;
    let mut size = usize::from(byte & 0x0f);
    let mut shift = 4;
    while byte & 0x80 != 0 {
        if shift >= usize::BITS {
            bail!("corrupt packfile: object size overflow");
        }
        byte = take_byte(pack, pos)?;
        size |= usize::from(byte & 0x7f) << shift;
        shift += 7;
    }
    Ok((kind, size))
}

/// Reads the distance to the base entry of an offset delta.
fn take_delta_distance(pack: &[u8], pos: &mut usize) -> Result<usize> {
    let mut byte = take_byte(pack, pos)?;
    let mut distance = usize::from(byte & 0x7f);
    while byte & 0x80 != 0 {
        byte = take_byte(pack, pos)?;
        distance = ((distance + 1) << 7) | usize::from(byte & 0x7f);
    }
    Ok(distance)
}

/// Inflates one zlib stream of `size` output bytes, advancing `pos` past it.
fn inflate(pack: &[u8], pos: &mut usize, size: usize) -> Result<Vec<u8>> {
    let corrupt = |reason: &str| anyhow::anyhow!("corrupt packfile: {reason}");
    let input = |consumed: usize| {
        pack.get(*pos + consumed..)
            .ok_or_else(|| corrupt("truncated zlib stream"))
    };
    let invalid =
        |error: flate2::DecompressError| corrupt(&format!("invalid zlib stream: {error}"));

    let mut out = vec![0u8; size];
    let mut decompress = Decompress::new(true);
    let (mut consumed, mut written) = (0, 0);
    loop {
        let status = decompress
            .decompress(input(consumed)?, &mut out[written..], FlushDecompress::None)
            .map_err(invalid)?;
        let next_consumed = decompress.total_in() as usize;
        let next_written = decompress.total_out() as usize;
        match status {
            Status::StreamEnd => {
                consumed = next_consumed;
                written = next_written;
                break;
            }
            // The output is complete, so only the checksum trailer can remain.
            Status::Ok if next_written >= size => {
                let status = decompress
                    .decompress(input(next_consumed)?, &mut [], FlushDecompress::Finish)
                    .map_err(invalid)?;
                if status != Status::StreamEnd {
                    return Err(corrupt("object does not match its size"));
                }
                consumed = decompress.total_in() as usize;
                written = decompress.total_out() as usize;
                break;
            }
            Status::Ok if next_consumed != consumed || next_written != written => {
                consumed = next_consumed;
                written = next_written;
            }
            _ => return Err(corrupt("truncated zlib stream")),
        }
    }
    *pos += consumed;
    if written != size {
        return Err(corrupt("object does not match its size"));
    }
    Ok(out)
}

fn take_byte(data: &[u8], pos: &mut usize) -> Result<u8> {
    let byte = *data
        .get(*pos)
        .ok_or_else(|| anyhow::anyhow!("corrupt packfile: unexpected end"))?;
    *pos += 1;
    Ok(byte)
}

/// Reads the little-endian base-128 size at the start of a delta header.
fn take_size(delta: &[u8], pos: &mut usize) -> Result<usize> {
    let mut size = 0;
    let mut shift = 0;
    loop {
        let byte = take_byte(delta, pos)?;
        size |= usize::from(byte & 0x7f) << shift;
        if byte & 0x80 == 0 {
            return Ok(size);
        }
        shift += 7;
        if shift >= usize::BITS {
            bail!("corrupt packfile: delta size overflow");
        }
    }
}

fn apply_delta(base: &[u8], delta: &[u8]) -> Result<Vec<u8>> {
    let corrupt = |reason: &str| anyhow::anyhow!("corrupt packfile: {reason}");
    let mut pos = 0;
    if take_size(delta, &mut pos)? != base.len() {
        return Err(corrupt("delta base size mismatch"));
    }
    let result_size = take_size(delta, &mut pos)?;
    let mut result = Vec::with_capacity(result_size);

    while pos < delta.len() {
        let opcode = take_byte(delta, &mut pos)?;
        if opcode & 0x80 != 0 {
            let mut offset = 0;
            for bit in 0..4 {
                if opcode & (1 << bit) != 0 {
                    offset |= usize::from(take_byte(delta, &mut pos)?) << (8 * bit);
                }
            }
            let mut size = 0;
            for bit in 4..7 {
                if opcode & (1 << bit) != 0 {
                    size |= usize::from(take_byte(delta, &mut pos)?) << (8 * (bit - 4));
                }
            }
            let size = if size == 0 { 0x10000 } else { size };
            let end = offset
                .checked_add(size)
                .ok_or_else(|| corrupt("delta copy out of bounds"))?;
            result.extend_from_slice(
                base.get(offset..end)
                    .ok_or_else(|| corrupt("delta copy out of bounds"))?,
            );
        } else if opcode != 0 {
            let end = pos
                .checked_add(usize::from(opcode))
                .ok_or_else(|| corrupt("delta insert out of bounds"))?;
            result.extend_from_slice(
                delta
                    .get(pos..end)
                    .ok_or_else(|| corrupt("delta insert out of bounds"))?,
            );
            pos = end;
        } else {
            return Err(corrupt("invalid delta op"));
        }
    }
    if result.len() != result_size {
        return Err(corrupt("delta result size mismatch"));
    }
    Ok(result)
}

pub fn parse_commit(data: &[u8]) -> Result<Commit> {
    let text = String::from_utf8_lossy(data);
    let (header, message) = text.split_once("\n\n").unwrap_or((&text, ""));
    let mut commit = Commit {
        tree: String::new(),
        parents: Vec::new(),
        author: String::new(),
        author_time: 0,
        author_offset: 0,
        committer_time: 0,
        summary: String::new(),
        description: None,
    };

    for line in header.lines() {
        // Continuation lines belong to the header above them.
        if line.starts_with(' ') {
            continue;
        }
        let (key, value) = line.split_once(' ').unwrap_or((line, ""));
        match key {
            "tree" => commit.tree = value.to_owned(),
            "parent" => commit.parents.push(value.to_owned()),
            "author" => {
                let (author, time, offset) = parse_actor(value)?;
                commit.author = author;
                commit.author_time = time;
                commit.author_offset = offset;
            }
            "committer" => commit.committer_time = parse_actor(value)?.1,
            _ => {}
        }
    }
    if commit.tree.len() != 40 {
        bail!("corrupt commit: missing tree");
    }

    let mut paragraphs = message
        .split("\n\n")
        .map(str::trim)
        .filter(|paragraph| !paragraph.is_empty());
    if let Some(title) = paragraphs.next() {
        commit.summary = title
            .split('\n')
            .map(str::trim)
            .collect::<Vec<_>>()
            .join(" ");
    }
    let body = paragraphs.collect::<Vec<_>>().join("\n\n");
    if !body.is_empty() {
        commit.description = Some(body);
    }
    Ok(commit)
}

/// Splits `name <email> seconds offset` into the name, timestamp and offset in seconds.
fn parse_actor(value: &str) -> Result<(String, i64, i32)> {
    let corrupt = || anyhow::anyhow!("corrupt commit: malformed author");
    let (name, rest) = value.rsplit_once(" <").ok_or_else(corrupt)?;
    let (_, stamp) = rest.split_once("> ").ok_or_else(corrupt)?;
    let (seconds, offset) = stamp.split_once(' ').ok_or_else(corrupt)?;
    let seconds = seconds.parse::<i64>().map_err(|_| corrupt())?;
    let (sign, digits) = match offset.as_bytes().split_first() {
        Some((sign @ (b'+' | b'-'), digits)) if digits.len() == 4 => (*sign, digits),
        _ => return Err(corrupt()),
    };
    let hours: i32 = std::str::from_utf8(&digits[..2])?.parse()?;
    let minutes: i32 = std::str::from_utf8(&digits[2..])?.parse()?;
    let offset = (hours * 3600 + minutes * 60) * if sign == b'-' { -1 } else { 1 };
    Ok((name.trim().to_owned(), seconds, offset))
}

pub fn parse_tree(data: &[u8]) -> Result<Vec<TreeEntry>> {
    let mut entries = Vec::new();
    let mut pos = 0;
    while pos < data.len() {
        let corrupt = || anyhow::anyhow!("corrupt tree");
        let space = pos
            + data[pos..]
                .iter()
                .position(|&byte| byte == b' ')
                .ok_or_else(corrupt)?;
        let terminator = space
            + 1
            + data[space + 1..]
                .iter()
                .position(|&byte| byte == 0)
                .ok_or_else(corrupt)?;
        let kind = match &data[pos..space] {
            b"40000" => EntryKind::Tree,
            b"160000" => EntryKind::Submodule,
            _ => EntryKind::Blob,
        };
        entries.push(TreeEntry {
            name: data[space + 1..terminator].to_vec(),
            id: hex(data
                .get(terminator + 1..terminator + 21)
                .ok_or_else(corrupt)?),
            kind,
        });
        pos = terminator + 21;
    }
    Ok(entries)
}

/// The object an annotated tag points at.
pub fn parse_tag(data: &[u8]) -> Result<String> {
    let line = data
        .split(|&byte| byte == b'\n')
        .next()
        .ok_or_else(|| anyhow::anyhow!("corrupt tag"))?;
    let target = line
        .strip_prefix(b"object ")
        .ok_or_else(|| anyhow::anyhow!("corrupt tag: missing object"))?;
    Ok(String::from_utf8_lossy(target).trim().to_owned())
}

pub fn object_id(kind: &str, data: &[u8]) -> String {
    let mut hasher = Sha1::new();
    hasher.update(format!("{kind} {}\0", data.len()));
    hasher.update(data);
    hex(&hasher.finalize())
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

pub fn is_binary(data: &[u8]) -> bool {
    data.iter().take(8000).any(|&byte| byte == 0)
}

/// Blob changes between two `path → blob id` maps as `(path, old id, new id)`, sorted by path.
pub fn changed_blobs(
    old: &HashMap<String, String>,
    new: &HashMap<String, String>,
) -> Vec<(String, Option<String>, Option<String>)> {
    let mut paths: Vec<&str> = old.keys().chain(new.keys()).map(String::as_str).collect();
    paths.sort_unstable();
    paths.dedup();

    paths
        .into_iter()
        .filter_map(|path| {
            let (before, after) = (old.get(path), new.get(path));
            (before != after).then(|| (path.to_owned(), before.cloned(), after.cloned()))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::io::Write as _;

    use anyhow::Result;
    use sha1::{Digest, Sha1};

    use super::{
        EntryKind, FLUSH, Object, changed_blobs, object_id, parse_commit, parse_info_refs,
        parse_pack, parse_tag, parse_tree, push_pkt, transport_url, unpack_upload_pack,
        upload_pack_request,
    };

    fn zlib(data: &[u8]) -> Result<Vec<u8>> {
        let mut encoder =
            flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
        encoder.write_all(data)?;
        Ok(encoder.finish()?)
    }

    /// Encodes a delta base distance the way `git pack-objects` does.
    fn distance(mut value: usize) -> Vec<u8> {
        let mut buffer = [0u8; 16];
        let mut position = buffer.len() - 1;
        buffer[position] = (value & 0x7f) as u8;
        loop {
            value >>= 7;
            if value == 0 {
                break;
            }
            position -= 1;
            value -= 1;
            buffer[position] = 0x80 | (value & 0x7f) as u8;
        }
        buffer[position..].to_vec()
    }

    #[test]
    fn pack_decodes_base_and_delta_entries() -> Result<()> {
        let base = b"hello world\n";
        let base_stream = zlib(base)?;
        let mut pack = b"PACK".to_vec();
        pack.extend_from_slice(&2u32.to_be_bytes());
        pack.extend_from_slice(&3u32.to_be_bytes());

        pack.push(0x3c);
        pack.extend_from_slice(&base_stream);

        // copy `hello `, insert `brave `, copy `world\n`
        let delta = [
            0x0c, 0x12, 0x90, 0x06, 0x06, b'b', b'r', b'a', b'v', b'e', b' ', 0x91, 0x06, 0x06,
        ];
        pack.push((6 << 4) | delta.len() as u8);
        pack.extend_from_slice(&distance(1 + base_stream.len()));
        pack.extend_from_slice(&zlib(&delta)?);

        let delta = [0x0c, 0x0b, 0x90, 0x0b];
        pack.push((7 << 4) | delta.len() as u8);
        let mut hasher = Sha1::new();
        hasher.update(b"blob 12\0");
        hasher.update(base);
        pack.extend_from_slice(&hasher.finalize());
        pack.extend_from_slice(&zlib(&delta)?);
        pack.extend_from_slice(&[0u8; 20]);

        let objects = parse_pack(&pack, &HashMap::new())?;
        assert_eq!(objects.len(), 3);
        for expected in ["hello world\n", "hello brave world\n", "hello world"] {
            let expected = Object::Blob(expected.as_bytes().to_vec());
            let id = object_id("blob", expected.data());
            assert_eq!(
                objects.iter().find(|(found, _)| *found == id),
                Some(&(id, expected))
            );
        }
        Ok(())
    }

    #[test]
    fn info_refs_parses_caps_symref_and_peeled_tags() -> Result<()> {
        let head = "3ca12180fd5248fb67da7463a98994427e721d83";
        let peeled = "a249174026968183ea51d047fb81c1d0953722b7";
        let mut body = Vec::new();
        push_pkt(&mut body, b"# service=git-upload-pack\n");
        body.extend_from_slice(FLUSH);
        push_pkt(
            &mut body,
            format!(
                "{head} HEAD\0multi_ack thin-pack side-band-64k ofs-delta shallow filter symref=HEAD:refs/heads/master agent=git/2.53.0"
            )
            .as_bytes(),
        );
        push_pkt(&mut body, format!("{head} refs/heads/master\n").as_bytes());
        push_pkt(&mut body, format!("{head} refs/heads/dev\n").as_bytes());
        push_pkt(&mut body, format!("{head} refs/tags/v0.2.0\n").as_bytes());
        push_pkt(
            &mut body,
            format!("{peeled} refs/tags/v0.2.0^{{}}\n").as_bytes(),
        );
        body.extend_from_slice(FLUSH);

        let advertisement = parse_info_refs(&body)?;
        assert!(advertisement.capabilities.contains(&"filter".to_owned()));
        assert!(
            advertisement
                .capabilities
                .contains(&"symref=HEAD:refs/heads/master".to_owned())
        );
        assert_eq!(
            advertisement.default_branch.as_deref(),
            Some("refs/heads/master")
        );
        assert_eq!(advertisement.head.as_deref(), Some(head));
        assert_eq!(advertisement.refs.len(), 5);
        assert_eq!(
            transport_url("grasp://relay.ngit.dev/x.git/"),
            "https://relay.ngit.dev/x.git"
        );
        Ok(())
    }

    #[test]
    fn upload_pack_request_lists_filter_capability() -> Result<()> {
        let want = "3ca12180fd5248fb67da7463a98994427e721d83";
        let have = "a249174026968183ea51d047fb81c1d0953722b7";
        let request = upload_pack_request(
            &[want],
            &["ofs-delta", "filter"],
            Some(1),
            Some("blob:none"),
            &[have],
        );

        let mut expected = Vec::new();
        push_pkt(
            &mut expected,
            format!(
                "want {want} ofs-delta filter agent=signed/{}\n",
                env!("CARGO_PKG_VERSION")
            )
            .as_bytes(),
        );
        push_pkt(&mut expected, b"deepen 1\n");
        push_pkt(&mut expected, b"filter blob:none\n");
        expected.extend_from_slice(FLUSH);
        push_pkt(&mut expected, format!("have {have}\n").as_bytes());
        push_pkt(&mut expected, b"done\n");
        assert_eq!(request, expected);
        Ok(())
    }

    #[test]
    fn commit_header_parses_time_and_parents() -> Result<()> {
        let lines = [
            "tree 4b825dc642cb6eb9a060e54bf8d69288fbee4904",
            "parent 3ca12180fd5248fb67da7463a98994427e721d83",
            "author Ada Lovelace <ada@x> 1700000000 +0700",
            "committer Ada Lovelace <ada@x> 1700000001 +0000",
            "gpgsig -----BEGIN PGP SIGNATURE-----",
            " ",
            " iQEcBAABCgAGBQJM",
            " -----END PGP SIGNATURE-----",
            "",
            "title line",
            "second",
            "",
            "body",
        ];
        let commit = parse_commit(lines.join("\n").as_bytes())?;
        assert_eq!(commit.summary, "title line second");
        assert_eq!(commit.description.as_deref(), Some("body"));
        assert_eq!(commit.author, "Ada Lovelace");
        assert_eq!(commit.author_time, 1_700_000_000);
        assert_eq!(commit.author_offset, 25_200);
        assert_eq!(commit.committer_time, 1_700_000_001);
        assert_eq!(commit.parents, ["3ca12180fd5248fb67da7463a98994427e721d83"]);
        assert_eq!(commit.tree, "4b825dc642cb6eb9a060e54bf8d69288fbee4904");
        Ok(())
    }

    #[test]
    fn changed_blobs_reports_added_deleted_modified_in_path_order() {
        let old = HashMap::from([
            ("a.rs".to_owned(), "1".to_owned()),
            ("b.rs".to_owned(), "2".to_owned()),
            ("c.rs".to_owned(), "3".to_owned()),
        ]);
        let new = HashMap::from([
            ("b.rs".to_owned(), "9".to_owned()),
            ("c.rs".to_owned(), "3".to_owned()),
            ("d.rs".to_owned(), "4".to_owned()),
        ]);
        assert_eq!(
            changed_blobs(&old, &new),
            [
                ("a.rs".to_owned(), Some("1".to_owned()), None),
                (
                    "b.rs".to_owned(),
                    Some("2".to_owned()),
                    Some("9".to_owned())
                ),
                ("d.rs".to_owned(), None, Some("4".to_owned())),
            ]
        );
    }

    #[test]
    fn upload_pack_response_demuxes_side_bands() -> Result<()> {
        let mut body = Vec::new();
        push_pkt(
            &mut body,
            b"shallow 3ca12180fd5248fb67da7463a98994427e721d83\n",
        );
        push_pkt(&mut body, b"NAK\n");
        body.extend_from_slice(FLUSH);
        push_pkt(&mut body, b"\x02enumerating objects\n");
        push_pkt(&mut body, b"\x01PACK\x00\x00");
        push_pkt(&mut body, b"\x01\x00\x02");
        body.extend_from_slice(FLUSH);
        assert_eq!(unpack_upload_pack(&body, true)?, b"PACK\x00\x00\x00\x02");

        let mut plain = Vec::new();
        push_pkt(&mut plain, b"NAK\n");
        plain.extend_from_slice(FLUSH);
        plain.extend_from_slice(b"PACK\x00\x00\x00\x02");
        assert_eq!(unpack_upload_pack(&plain, false)?, b"PACK\x00\x00\x00\x02");

        let mut failed = Vec::new();
        push_pkt(&mut failed, b"\x03fatal: bad object\n");
        assert!(unpack_upload_pack(&failed, true).is_err());
        Ok(())
    }

    #[test]
    fn tree_and_tag_entries_parse() -> Result<()> {
        let blob_id: [u8; 20] = (1..=20).collect::<Vec<u8>>().as_slice().try_into()?;
        let tree_id: [u8; 20] = (0x21..=0x34).collect::<Vec<u8>>().as_slice().try_into()?;
        let mut tree = Vec::new();
        tree.extend_from_slice(b"100644 Cargo.toml\0");
        tree.extend_from_slice(&blob_id);
        tree.extend_from_slice(b"40000 src\0");
        tree.extend_from_slice(&tree_id);
        tree.extend_from_slice(b"160000 vendor\0");
        tree.extend_from_slice(&blob_id);

        let tree = parse_tree(&tree)?;
        assert_eq!(tree.len(), 3);
        assert_eq!(tree[0].name, b"Cargo.toml");
        assert_eq!(tree[0].kind, EntryKind::Blob);
        assert_eq!(tree[0].id, "0102030405060708090a0b0c0d0e0f1011121314");
        assert_eq!(tree[1].kind, EntryKind::Tree);
        assert_eq!(tree[1].id, "2122232425262728292a2b2c2d2e2f3031323334");
        assert_eq!(tree[2].kind, EntryKind::Submodule);
        assert_eq!(
            parse_tag(
                b"object 3ca12180fd5248fb67da7463a98994427e721d83\ntype commit\ntag v0.2.0\n"
            )?,
            "3ca12180fd5248fb67da7463a98994427e721d83"
        );
        Ok(())
    }
}
