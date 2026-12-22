//! A selected account ZIP is one resumable source. Read its conversation
//! shards in place and leave account details, attachments and viewers unopened.
use std::collections::HashSet;
use std::fs::File;
use std::io::BufReader;
use std::path::Path;

use anyhow::{Context, Result, ensure};
use zip::ZipArchive;

use super::super::source_read::changed_source;
use super::export_reader::{self, ExportInput};
use super::{ChatGptConnector, NormalizedConversation, SourceSnapshot};

type Archive = ZipArchive<BufReader<File>>;

pub(super) fn is_candidate(path: &Path) -> bool {
    path.extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("zip"))
}

fn open(path: &Path) -> Result<Option<(Archive, Vec<String>)>> {
    let file = File::open(path)?;
    let archive = match ZipArchive::new(BufReader::new(file)) {
        Ok(archive) => archive,
        Err(zip::result::ZipError::InvalidArchive(_)) => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    if !["index.html", "chat.html"]
        .iter()
        .any(|viewer| archive.index_for_name_raw(viewer.as_bytes()).is_some())
    {
        return Ok(None);
    }
    let mut names: Vec<_> = archive
        .file_names_raw()
        .filter_map(|name| std::str::from_utf8(name).ok())
        .filter(|name| ChatGptConnector::is_export_name(Some(name)))
        .map(str::to_owned)
        .collect();
    names.sort();
    Ok((!names.is_empty()).then_some((archive, names)))
}

pub(super) fn admitted(path: &Path) -> bool {
    // ZIP is a shared extension. Claim only a readable account export layout.
    open(path).is_ok_and(|candidate| candidate.is_some())
}

fn read_member<'a>(
    archive: &'a mut Archive,
    name: &str,
    limit: u64,
) -> Result<ExportInput<zip::read::ZipFile<'a, BufReader<File>>>> {
    let options = zip::ZipReadOptions::new().enforce_header_consistency(true);
    let member = archive.by_name_with_options(name, options)?;
    ensure!(
        member.is_file() && !member.is_symlink(),
        "conversation member must be a regular file"
    );
    let size = member.size();
    ExportInput::open(member, size, limit)
}

pub(super) fn scan(
    path: &Path,
    snapshot: &SourceSnapshot,
    deliver: &mut dyn FnMut(NormalizedConversation) -> Result<()>,
    defer: &mut dyn FnMut(&Path, anyhow::Error),
) -> Result<Option<usize>> {
    // Validate every shard before the first callback. Reopening members lets
    // large shards stream both passes without extracting them to disk.
    let validated = (|| -> Result<_> {
        let (mut archive, members) =
            open(path)?.ok_or_else(|| changed_source("ChatGPT ZIP contents changed"))?;
        let limit = export_reader::configured_limit()?;
        let mut ids = HashSet::new();
        for name in &members {
            let mut input =
                read_member(&mut archive, name, limit).with_context(|| format!("read {name}"))?;
            ChatGptConnector::validate_export(&mut input, &mut ids)
                .with_context(|| format!("parse {name}"))?;
        }
        snapshot.check(path)?;
        Ok((archive, members, ids, limit))
    })();
    let (mut archive, members, mut ids, limit) = match validated {
        Ok(validated) => validated,
        Err(error) => {
            defer(
                path,
                error.context(format!("read ChatGPT ZIP {}", path.display())),
            );
            return Ok(None);
        }
    };
    let mut emitted = 0;
    for name in &members {
        let mut input = match read_member(&mut archive, name, limit).and_then(|input| {
            snapshot.check(path)?;
            Ok(input)
        }) {
            Ok(input) => input,
            Err(error) => {
                defer(
                    path,
                    error.context(format!("read {name} from {}", path.display())),
                );
                return Ok(None);
            }
        };
        let Some(count) = ChatGptConnector::emit_export(
            path,
            &mut input,
            &mut ids,
            Some(name),
            snapshot,
            deliver,
            defer,
        )?
        else {
            return Ok(None);
        };
        emitted += count;
    }
    Ok(Some(emitted))
}
