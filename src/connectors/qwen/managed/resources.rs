//! Bounded, integrity-checked reads of one Qwen Managed session's resources.
//!
//! Producer oracle: QwenLM/qwen-code at
//! 635a76be0bbd924ef41f606ed6e7fb63ee0af200, managed-session-resources.ts.
//! Resources are immutable observations for one scan, even when a producer
//! subsequently republishes a mutable resource ID.

use std::collections::BTreeMap;
use std::fmt;
use std::fs::{self, File, Metadata};
use std::io::{self, Read};
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::time::UNIX_EPOCH;

use anyhow::{Context, Result};
use serde_json::Value;
use sha2::{Digest, Sha256};
use unicode_normalization::UnicodeNormalization;

use crate::connectors::scan::{DiscoveredSourceFile, DiscoveredSourceRole, ScanRoot};
use crate::connectors::source_read::{BudgetReader, SourceSnapshot, changed_source};
use crate::connectors::utils::{MAX_SCAN_FILE_BYTES, path_is_excluded};

const MAX_RESOURCE_BYTES: u64 = 64 * 1024 * 1024;
const MAX_SAFE_SEQUENCE: u64 = 9_007_199_254_740_990;
const REF_FIELDS: [&str; 5] = [
    "resourceId",
    "kind",
    "schemaVersion",
    "byteLength",
    "digest",
];

/// A required excluded resource makes its owning bundle inadmissible. An
/// optional resource may be ignored by its caller without poisoning the reader.
#[derive(Debug)]
pub(super) struct ExcludedResource {
    pub(super) path: PathBuf,
}

impl fmt::Display for ExcludedResource {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "Qwen managed resource is excluded: {}",
            self.path.display()
        )
    }
}

impl std::error::Error for ExcludedResource {}

/// Validate both reference components and the session ID used by the caller
/// before joining a session-owned resource root.
pub(super) fn validate_component(value: &str) -> Result<()> {
    let drive_prefix = value.as_bytes().get(1) == Some(&b':')
        && value
            .as_bytes()
            .first()
            .is_some_and(u8::is_ascii_alphabetic);
    let mut components = Path::new(value).components();
    if value.is_empty()
        || value.len() > 512
        || value.chars().any(char::is_control)
        || !value.nfc().eq(value.chars())
        || value.contains(['/', '\\'])
        || matches!(value, "." | "..")
        || drive_prefix
        || !matches!(components.next(), Some(Component::Normal(_)))
        || components.next().is_some()
    {
        return Err(invalid(
            "Qwen managed resource identity is not a safe path component",
        ));
    }
    #[cfg(windows)]
    validate_windows_component(value)?;
    Ok(())
}

#[cfg(windows)]
fn validate_windows_component(value: &str) -> Result<()> {
    let stem = value
        .split('.')
        .next()
        .unwrap_or(value)
        .trim_end_matches(' ')
        .to_ascii_uppercase();
    if value.contains(':')
        || value.ends_with(['.', ' '])
        || matches!(
            stem.as_str(),
            "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
        )
        || ["COM", "LPT"].into_iter().any(|prefix| {
            stem.strip_prefix(prefix).is_some_and(|suffix| {
                matches!(
                    suffix,
                    "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"
                )
            })
        })
    {
        return Err(invalid(
            "Qwen managed resource identity names a Windows path alias",
        ));
    }
    Ok(())
}

#[derive(Clone, PartialEq, Eq)]
struct ResourceRef {
    kind: String,
    resource_id: String,
    byte_length: u64,
    digest: [u8; 32],
}

impl ResourceRef {
    fn parse(value: &Value) -> Result<Self> {
        let object = value
            .as_object()
            .ok_or_else(|| invalid("Qwen managed resource reference must be an object"))?;
        if object.len() != REF_FIELDS.len()
            || REF_FIELDS.iter().any(|field| !object.contains_key(*field))
        {
            return Err(invalid(
                "Qwen managed resource reference has unexpected or missing fields",
            ));
        }
        let component = |field: &str| -> Result<String> {
            let value = object[field].as_str().ok_or_else(|| {
                invalid(format!("Qwen managed resource {field} must be a string"))
            })?;
            validate_component(value)?;
            Ok(value.to_owned())
        };
        if object["schemaVersion"].as_u64() != Some(1) {
            return Err(invalid("unsupported Qwen managed resource schemaVersion"));
        }
        let byte_length = object["byteLength"]
            .as_u64()
            .filter(|length| *length <= MAX_SAFE_SEQUENCE)
            .ok_or_else(|| {
                invalid("Qwen managed resource byteLength is not a safe nonnegative integer")
            })?;
        let digest = object["digest"]
            .as_str()
            .filter(|digest| {
                digest.len() == 64
                    && digest
                        .bytes()
                        .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
            })
            .ok_or_else(|| {
                invalid("Qwen managed resource digest must be 64 lowercase SHA-256 hex digits")
            })?;
        let mut decoded = [0_u8; 32];
        for (output, pair) in decoded.iter_mut().zip(digest.as_bytes().chunks_exact(2)) {
            *output = (hex_nibble(pair[0]) << 4) | hex_nibble(pair[1]);
        }
        Ok(Self {
            kind: component("kind")?,
            resource_id: component("resourceId")?,
            byte_length,
            digest: decoded,
        })
    }
}

const fn hex_nibble(byte: u8) -> u8 {
    if byte <= b'9' {
        byte - b'0'
    } else {
        byte - b'a' + 10
    }
}

struct DirectorySnapshot {
    path: PathBuf,
    metadata: Metadata,
}

impl DirectorySnapshot {
    fn capture(path: PathBuf) -> Result<Self> {
        let metadata = fs::symlink_metadata(&path).with_context(|| {
            format!("observe Qwen managed resource directory {}", path.display())
        })?;
        if metadata.file_type().is_symlink() || !metadata.is_dir() {
            return Err(invalid(format!(
                "Qwen managed resource directory is not a real directory: {}",
                path.display()
            )));
        }
        Ok(Self { path, metadata })
    }

    fn check(&self) -> Result<()> {
        let current = fs::symlink_metadata(&self.path)?;
        if current.file_type().is_symlink()
            || !current.is_dir()
            || !same_directory(&self.metadata, &current)
        {
            return Err(changed(&self.path));
        }
        Ok(())
    }
}

#[cfg(unix)]
fn same_directory(before: &Metadata, after: &Metadata) -> bool {
    use std::os::unix::fs::MetadataExt;
    before.dev() == after.dev() && before.ino() == after.ino()
}

#[cfg(not(unix))]
fn same_directory(before: &Metadata, after: &Metadata) -> bool {
    before
        .created()
        .ok()
        .zip(after.created().ok())
        .is_some_and(|(before, after)| before == after)
}

#[cfg(unix)]
fn same_file_identity(before: &Metadata, after: &Metadata) -> bool {
    use std::os::unix::fs::MetadataExt;
    same_directory(before, after)
        && before.ctime() == after.ctime()
        && before.ctime_nsec() == after.ctime_nsec()
}

#[cfg(not(unix))]
fn same_file_identity(before: &Metadata, after: &Metadata) -> bool {
    same_directory(before, after)
}

fn check_file_metadata(path: &Path, expected: &Metadata, current: &Metadata) -> Result<()> {
    if current.file_type().is_symlink()
        || !current.is_file()
        || current.len() != expected.len()
        || current.modified()? != expected.modified()?
        || !same_file_identity(expected, current)
    {
        return Err(changed(path));
    }
    Ok(())
}

struct CachedResource {
    bytes: Arc<Vec<u8>>,
    snapshot: SourceSnapshot,
    directory: DirectorySnapshot,
}

enum CachedFailure {
    Excluded(PathBuf),
    Io(io::ErrorKind, String),
}

impl CachedFailure {
    fn capture(error: &anyhow::Error) -> Self {
        if let Some(excluded) = error.downcast_ref::<ExcludedResource>() {
            Self::Excluded(excluded.path.clone())
        } else {
            let kind = error
                .downcast_ref::<io::Error>()
                .map_or(io::ErrorKind::Other, io::Error::kind);
            Self::Io(kind, format!("{error:#}"))
        }
    }

    fn error(&self) -> anyhow::Error {
        match self {
            Self::Excluded(path) => ExcludedResource { path: path.clone() }.into(),
            Self::Io(kind, message) => io::Error::new(*kind, message.clone()).into(),
        }
    }
}

struct CacheEntry {
    reference: ResourceRef,
    result: std::result::Result<CachedResource, CachedFailure>,
}

/// Shared bytes make duplicate refs cheap during dependency enumeration and
/// projection. Failed identical reads are also cached, so repeated corrupt
/// optional refs cannot consume an unbounded amount of I/O.
pub(super) struct ResourceReader {
    resource_root: PathBuf,
    root: ScanRoot,
    excluded_paths: Vec<PathBuf>,
    files: Vec<DiscoveredSourceFile>,
    entries: BTreeMap<PathBuf, CacheEntry>,
    directories: Option<[DirectorySnapshot; 2]>,
    bytes_read: u64,
    resource_limit: u64,
    total_limit: u64,
}

impl ResourceReader {
    pub(super) const fn new(
        resource_root: PathBuf,
        root: ScanRoot,
        excluded_paths: Vec<PathBuf>,
    ) -> Self {
        Self {
            resource_root,
            root,
            excluded_paths,
            files: Vec::new(),
            entries: BTreeMap::new(),
            directories: None,
            bytes_read: 0,
            resource_limit: MAX_RESOURCE_BYTES,
            total_limit: MAX_SCAN_FILE_BYTES,
        }
    }

    pub(super) const fn files(&self) -> &[DiscoveredSourceFile] {
        self.files.as_slice()
    }

    pub(super) fn read(&mut self, reference: &Value) -> Result<Arc<Vec<u8>>> {
        let reference = ResourceRef::parse(reference)?;
        self.validate_root()?;
        let path = self
            .resource_root
            .join(&reference.kind)
            .join(&reference.resource_id);
        self.check_exclusions(&path)?;
        if let Some(entry) = self.entries.get(&path) {
            if entry.reference != reference {
                return Err(invalid(format!(
                    "conflicting Qwen managed references name the same resource: {}",
                    path.display()
                )));
            }
            return match &entry.result {
                Ok(resource) => {
                    self.check_directories()?;
                    self.check_resource(&path, resource)?;
                    Ok(Arc::clone(&resource.bytes))
                }
                Err(error) => Err(error.error()),
            };
        }

        let index = self.files.len();
        self.files.push(DiscoveredSourceFile::new(
            "qwen",
            &self.root,
            path.clone(),
            DiscoveredSourceRole::MetadataSidecar,
            false,
        ));
        let result = match self.read_resource(&path, &reference, index) {
            Ok((resource, directories)) => {
                if self.directories.is_none() {
                    self.directories = Some(directories);
                }
                self.files[index].required_for_reconstruction = true;
                Ok(resource)
            }
            Err(error) => Err(CachedFailure::capture(&error)),
        };
        let output = result
            .as_ref()
            .map(|resource| Arc::clone(&resource.bytes))
            .map_err(CachedFailure::error);
        self.entries.insert(path, CacheEntry { reference, result });
        output
    }

    /// Check only consumed resources. An unreadable optional title must not
    /// invalidate an otherwise complete conversation after its failure was
    /// intentionally ignored by the projection.
    pub(super) fn check(&self) -> Result<()> {
        self.check_directories()?;
        for (path, entry) in &self.entries {
            if let Ok(resource) = &entry.result {
                self.check_exclusions(path)?;
                self.check_resource(path, resource)?;
            }
        }
        Ok(())
    }

    fn validate_root(&self) -> Result<()> {
        if self
            .resource_root
            .components()
            .any(|component| component == Component::ParentDir)
        {
            return Err(invalid(
                "Qwen managed resource root contains parent traversal",
            ));
        }
        let session = self
            .resource_root
            .file_name()
            .and_then(|name| name.to_str())
            .ok_or_else(|| invalid("Qwen managed resource root has no session identity"))?;
        validate_component(session)?;
        if self
            .resource_root
            .parent()
            .and_then(Path::file_name)
            .is_none_or(|name| name != "resources")
        {
            return Err(invalid(
                "Qwen managed resource root is not a session under resources",
            ));
        }
        Ok(())
    }

    fn check_exclusions(&self, path: &Path) -> Result<()> {
        let candidates = [
            Some(self.root.path.as_path()),
            self.resource_root.parent(),
            Some(self.resource_root.as_path()),
            path.parent(),
            Some(path),
        ];
        if candidates
            .into_iter()
            .flatten()
            .any(|candidate| path_is_excluded(candidate, &self.excluded_paths))
        {
            return Err(ExcludedResource {
                path: path.to_owned(),
            }
            .into());
        }
        Ok(())
    }

    fn check_directories(&self) -> Result<()> {
        if let Some(directories) = &self.directories {
            self.check_exclusions(&self.resource_root)?;
            for directory in directories {
                directory.check()?;
            }
        }
        Ok(())
    }

    fn check_resource(&self, path: &Path, resource: &CachedResource) -> Result<()> {
        resource.directory.check()?;
        let metadata = fs::symlink_metadata(path)?;
        if metadata.file_type().is_symlink() || !metadata.is_file() {
            return Err(changed(path));
        }
        resource.snapshot.check(path)?;
        resource.directory.check()?;
        Ok(())
    }

    fn read_resource(
        &mut self,
        path: &Path,
        reference: &ResourceRef,
        index: usize,
    ) -> Result<(CachedResource, [DirectorySnapshot; 2])> {
        if reference.byte_length > self.resource_limit {
            return Err(invalid(
                "Qwen managed resource exceeds the 64 MiB resource limit",
            ));
        }
        self.check_directories()?;
        let resources = self
            .resource_root
            .parent()
            .ok_or_else(|| invalid("Qwen managed resource root has no resources parent"))?;
        let directory = path
            .parent()
            .ok_or_else(|| invalid("Qwen managed resource has no kind directory"))?;
        let directories = [
            DirectorySnapshot::capture(resources.to_owned())?,
            DirectorySnapshot::capture(self.resource_root.clone())?,
        ];
        let directory = DirectorySnapshot::capture(directory.to_owned())?;
        let metadata = fs::symlink_metadata(path)
            .with_context(|| format!("observe Qwen managed resource {}", path.display()))?;
        if metadata.file_type().is_symlink() || !metadata.is_file() {
            return Err(invalid(format!(
                "Qwen managed resource is not a regular file: {}",
                path.display()
            )));
        }
        let source = &mut self.files[index];
        source.size_bytes = Some(metadata.len());
        source.modified_at_ms = metadata.modified().ok().and_then(|modified| {
            modified
                .duration_since(UNIX_EPOCH)
                .ok()
                .and_then(|duration| i64::try_from(duration.as_millis()).ok())
        });
        if metadata.len() != reference.byte_length {
            return Err(invalid(format!(
                "Qwen managed resource length disagrees with its reference: {}",
                path.display()
            )));
        }
        let snapshot = SourceSnapshot::capture(source)?;
        let mut file = File::open(path)
            .with_context(|| format!("open Qwen managed resource {}", path.display()))?;
        for ancestor in &directories {
            ancestor.check()?;
        }
        directory.check()?;
        check_file_metadata(path, &metadata, &file.metadata()?)?;
        check_file_metadata(path, &metadata, &fs::symlink_metadata(path)?)?;
        snapshot.check(path)?;
        self.check_directories()?;
        self.check_exclusions(path)?;

        let bytes = self.read_bytes(&mut file, reference.byte_length)?;
        check_file_metadata(path, &metadata, &file.metadata()?)?;
        check_file_metadata(path, &metadata, &fs::symlink_metadata(path)?)?;
        snapshot.check(path)?;
        directory.check()?;
        for ancestor in &directories {
            ancestor.check()?;
        }
        self.check_directories()?;
        self.check_exclusions(path)?;
        if !Sha256::digest(&bytes).iter().copied().eq(reference.digest) {
            return Err(invalid(format!(
                "Qwen managed resource SHA-256 disagrees with its reference: {}",
                path.display()
            )));
        }
        Ok((
            CachedResource {
                bytes: Arc::new(bytes),
                snapshot,
                directory,
            },
            directories,
        ))
    }

    fn read_bytes(&mut self, file: &mut File, length: u64) -> Result<Vec<u8>> {
        let remaining = self.total_limit.saturating_sub(self.bytes_read);
        if length > remaining {
            return Err(invalid(
                "Qwen managed resources exceed the cumulative 100 MiB read limit",
            ));
        }
        let allocation = usize::try_from(length).context("Qwen managed resource length")?;
        let mut bytes = Vec::new();
        bytes
            .try_reserve_exact(allocation)
            .context("allocate bounded Qwen managed resource")?;
        bytes.resize(allocation, 0);
        let counted = CountedRead {
            file,
            bytes_read: &mut self.bytes_read,
        };
        let mut bounded = BudgetReader::new(counted, length);
        bounded
            .read_exact(&mut bytes)
            .context("read complete Qwen managed resource")?;
        // A probe is charged to the same cumulative budget. At its exact
        // boundary, the opened file's post-read size/identity checks establish
        // EOF without consuming a byte outside that budget.
        if length < remaining && bounded.read(&mut [0_u8; 1])? != 0 {
            return Err(invalid("Qwen managed resource grew while being read"));
        }
        Ok(bytes)
    }
}

struct CountedRead<'a> {
    file: &'a mut File,
    bytes_read: &'a mut u64,
}

impl Read for CountedRead<'_> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        let read = self.file.read(buffer)?;
        *self.bytes_read += read as u64;
        Ok(read)
    }
}

fn invalid(message: impl Into<String>) -> anyhow::Error {
    io::Error::new(io::ErrorKind::InvalidData, message.into()).into()
}

fn changed(path: &Path) -> anyhow::Error {
    changed_source(format!(
        "Qwen managed resource {} changed during scanning; retry required",
        path.display()
    ))
}

#[cfg(test)]
mod tests {
    use std::fmt::Write as _;

    use serde_json::json;

    use super::*;
    use crate::types::{Origin, Platform};

    fn digest(bytes: &[u8]) -> String {
        let mut result = String::with_capacity(64);
        for byte in Sha256::digest(bytes).iter() {
            write!(&mut result, "{byte:02x}").unwrap();
        }
        result
    }

    fn reference(kind: &str, resource_id: &str, bytes: &[u8]) -> Value {
        json!({
            "resourceId": resource_id,
            "kind": kind,
            "schemaVersion": 1,
            "byteLength": bytes.len(),
            "digest": digest(bytes),
        })
    }

    fn reader() -> (tempfile::TempDir, ResourceReader) {
        let temp = tempfile::tempdir().unwrap();
        let resource_root = temp.path().join("runtime/resources/session");
        fs::create_dir_all(&resource_root).unwrap();
        let root = ScanRoot::remote(
            temp.path().join("selected.jsonl"),
            Origin::remote("fixture-host"),
            Some(Platform::Linux),
        );
        let reader = ResourceReader::new(resource_root, root, Vec::new());
        (temp, reader)
    }

    fn publish(reader: &ResourceReader, kind: &str, id: &str, bytes: &[u8]) -> Value {
        let path = reader.resource_root.join(kind).join(id);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, bytes).unwrap();
        reference(kind, id, bytes)
    }

    #[test]
    fn checked_resources_keep_provenance_and_share_duplicate_payloads() {
        let (_temp, mut reader) = reader();
        let reference = publish(&reader, "managed-message", "one", b"payload");
        let first = reader.read(&reference).unwrap();
        let second = reader.read(&reference).unwrap();
        assert_eq!(first.as_slice(), b"payload");
        assert!(Arc::ptr_eq(&first, &second));
        assert_eq!(reader.files().len(), 1);
        let file = &reader.files()[0];
        assert_eq!(file.provider_slug, "qwen");
        assert_eq!(file.origin, reader.root.origin);
        assert_eq!(file.platform, reader.root.platform);
        assert_eq!(file.scan_root, reader.root.path);
        assert_eq!(file.role, DiscoveredSourceRole::MetadataSidecar);
        assert!(file.required_for_reconstruction);
        assert_eq!(file.size_bytes, Some(7));
        reader.check().unwrap();
    }

    #[test]
    fn components_reject_navigation_controls_drive_prefixes_and_non_nfc() {
        for component in [
            "",
            ".",
            "..",
            "../other",
            "nested/item",
            r"nested\item",
            "/absolute",
            r"C:\outside",
            "C:outside",
            r"\\server\share",
            "a\0b",
            "a\nb",
            "a\u{0085}b",
            "e\u{0301}",
        ] {
            assert!(validate_component(component).is_err(), "{component:?}");
        }
        assert!(validate_component(&"x".repeat(513)).is_err());
        let longest = "x".repeat(512);
        for component in [
            "resource-1",
            "managed-message",
            "é",
            "会話",
            longest.as_str(),
        ] {
            validate_component(component).unwrap();
        }
    }

    #[test]
    fn references_require_exact_supported_schema_and_canonical_digests() {
        let (_temp, mut reader) = reader();
        let valid = reference("managed-message", "one", b"payload");
        let mut extra = valid.clone();
        extra["path"] = json!("../outside");
        let mut missing = valid.clone();
        missing.as_object_mut().unwrap().remove("digest");
        let mut invalid = vec![Value::Null, json!([]), extra, missing];
        for (field, value) in [
            ("schemaVersion", json!(0)),
            ("schemaVersion", json!(2)),
            ("schemaVersion", json!("1")),
            ("byteLength", json!(-1)),
            ("byteLength", json!(1.5)),
            ("byteLength", json!(9_007_199_254_740_991_u64)),
            ("digest", json!("A".repeat(64))),
            ("digest", json!("0".repeat(63))),
            ("resourceId", json!("../other")),
            ("kind", json!(r"nested\kind")),
        ] {
            let mut candidate = valid.clone();
            candidate[field] = value;
            invalid.push(candidate);
        }
        for candidate in invalid {
            assert!(reader.read(&candidate).is_err(), "{candidate}");
        }
        assert!(reader.files().is_empty());
        reader.check().unwrap();
    }

    #[test]
    fn corrupt_attempts_are_discoverable_without_poisoning_successful_snapshots() {
        let (_temp, mut reader) = reader();
        reader.resource_limit = 4;
        reader.total_limit = 8;
        let mut corrupt = publish(&reader, "message", "bad", b"nope");
        corrupt["digest"] = json!(digest(b"good"));
        assert!(reader.read(&corrupt).is_err());
        assert!(reader.read(&corrupt).is_err());
        let missing = reference("message", "missing", b"lost");
        assert!(reader.read(&missing).is_err());
        let healthy = publish(&reader, "message", "good", b"okay");
        assert_eq!(reader.read(&healthy).unwrap().as_slice(), b"okay");
        assert_eq!(reader.files().len(), 3);
        assert!(!reader.files()[0].required_for_reconstruction);
        assert!(!reader.files()[1].required_for_reconstruction);
        assert!(reader.files()[2].required_for_reconstruction);
        fs::remove_file(reader.resource_root.join("message/bad")).unwrap();
        reader.check().unwrap();
    }

    #[test]
    fn identical_failed_refs_are_not_retried_after_the_file_changes() {
        let (_temp, mut reader) = reader();
        let mut reference = publish(&reader, "message", "one", b"wrong");
        reference["digest"] = json!(digest(b"right"));
        assert!(reader.read(&reference).is_err());
        fs::write(reader.resource_root.join("message/one"), b"right").unwrap();
        assert!(reader.read(&reference).is_err());
        reader.check().unwrap();
        let mut fresh = ResourceReader::new(
            reader.resource_root.clone(),
            reader.root.clone(),
            Vec::new(),
        );
        assert_eq!(fresh.read(&reference).unwrap().as_slice(), b"right");
    }

    #[test]
    fn conflicting_references_cannot_redefine_a_success_or_a_failed_attempt() {
        for first_is_valid in [true, false] {
            let (_temp, mut reader) = reader();
            let valid = publish(&reader, "message", "one", b"data");
            let mut different = valid.clone();
            different["digest"] = json!(digest(b"else"));
            let (first, second) = if first_is_valid {
                (&valid, &different)
            } else {
                (&different, &valid)
            };
            assert_eq!(reader.read(first).is_ok(), first_is_valid);
            let error = reader.read(second).unwrap_err();
            assert!(error.to_string().contains("conflicting"));
            assert_eq!(reader.files().len(), 1);
            reader.check().unwrap();
        }
    }

    #[test]
    fn per_resource_and_cumulative_limits_apply_to_unique_reads() {
        let (_temp, mut reader) = reader();
        reader.resource_limit = 4;
        reader.total_limit = 8;
        let first_ref = publish(&reader, "message", "one", b"1234");
        let second_ref = publish(&reader, "message", "two", b"abcd");
        let first = reader.read(&first_ref).unwrap();
        let second = reader.read(&second_ref).unwrap();
        assert_eq!(first.len() + second.len(), 8);
        assert!(Arc::ptr_eq(&first, &reader.read(&first_ref).unwrap()));
        let too_many = publish(&reader, "message", "three", b"x");
        assert!(reader.read(&too_many).is_err());
        let empty = publish(&reader, "message", "empty", b"");
        assert!(reader.read(&empty).unwrap().is_empty());
        let oversized = publish(&reader, "message", "large", b"12345");
        assert!(reader.read(&oversized).is_err());
        reader.check().unwrap();
    }

    #[test]
    fn producer_limit_rejects_known_oversized_resources_before_reading() {
        let (_temp, mut reader) = reader();
        let mut reference = reference("message", "large", b"");
        reference["byteLength"] = json!(MAX_RESOURCE_BYTES + 1);
        let error = reader.read(&reference).unwrap_err();
        assert!(error.to_string().contains("64 MiB"));
        assert_eq!(reader.bytes_read, 0);
        assert_eq!(reader.files().len(), 1);
        assert!(!reader.files()[0].required_for_reconstruction);
        reader.check().unwrap();
    }

    #[test]
    fn length_mismatch_does_not_retain_or_read_the_resource() {
        let (_temp, mut reader) = reader();
        let mut reference = publish(&reader, "message", "one", b"payload");
        reference["byteLength"] = json!(2);
        assert!(reader.read(&reference).is_err());
        assert_eq!(reader.bytes_read, 0);
        assert_eq!(reader.files()[0].size_bytes, Some(7));
        assert!(!reader.files()[0].required_for_reconstruction);
        reader.check().unwrap();
    }

    #[test]
    fn exclusions_omit_attempts_without_a_sticky_optional_failure() {
        let (_temp, reader) = reader();
        let hidden = publish(&reader, "metadata", "hidden", b"title");
        let visible = publish(&reader, "message", "visible", b"body");
        let hidden_path = reader.resource_root.join("metadata/hidden");
        for excluded in [
            hidden_path.clone(),
            hidden_path.parent().unwrap().to_owned(),
            reader.resource_root.clone(),
            reader.resource_root.parent().unwrap().to_owned(),
            reader.root.path.clone(),
        ] {
            let mut attempt = ResourceReader::new(
                reader.resource_root.clone(),
                reader.root.clone(),
                vec![excluded],
            );
            let error = attempt.read(&hidden).unwrap_err();
            assert!(error.downcast_ref::<ExcludedResource>().is_some());
            assert!(attempt.files().is_empty());
            attempt.check().unwrap();
        }
        let mut mixed = ResourceReader::new(
            reader.resource_root.clone(),
            reader.root.clone(),
            vec![hidden_path],
        );
        assert!(mixed.read(&hidden).unwrap_err().is::<ExcludedResource>());
        assert_eq!(mixed.read(&visible).unwrap().as_slice(), b"body");
        assert_eq!(mixed.files().len(), 1);
        mixed.check().unwrap();
    }

    #[test]
    fn successful_resources_are_checked_before_cached_reuse_and_completion() {
        let (_temp, mut reader) = reader();
        let reference = publish(&reader, "message", "one", b"payload");
        reader.read(&reference).unwrap();
        fs::remove_file(reader.resource_root.join("message/one")).unwrap();
        assert!(reader.read(&reference).is_err());
        assert!(reader.check().is_err());
    }

    #[test]
    fn unrelated_published_resources_do_not_invalidate_directory_identity() {
        let (_temp, mut reader) = reader();
        let first = publish(&reader, "message", "one", b"first");
        reader.read(&first).unwrap();
        let second = publish(&reader, "message", "two", b"second");
        reader.check().unwrap();
        reader.read(&second).unwrap();
        reader.check().unwrap();
    }

    #[test]
    fn root_traversal_is_refused_even_when_it_resolves_to_the_same_directory() {
        let (_temp, mut reader) = reader();
        let reference = publish(&reader, "message", "one", b"payload");
        reader.resource_root = reader
            .resource_root
            .parent()
            .unwrap()
            .join("../resources/session");
        assert!(reader.read(&reference).is_err());
        assert!(reader.files().is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn symlinks_at_every_session_owned_level_are_refused_before_payload_reads() {
        use std::os::unix::fs::symlink;

        for level in ["resources", "session", "kind", "leaf"] {
            let (temp, mut reader) = reader();
            let reference = publish(&reader, "message", "one", b"payload");
            let path = match level {
                "resources" => reader.resource_root.parent().unwrap().to_owned(),
                "session" => reader.resource_root.clone(),
                "kind" => reader.resource_root.join("message"),
                _ => reader.resource_root.join("message/one"),
            };
            let outside = temp.path().join("outside");
            fs::rename(&path, &outside).unwrap();
            symlink(&outside, &path).unwrap();
            assert!(reader.read(&reference).is_err(), "{level}");
            assert_eq!(reader.bytes_read, 0, "{level}");
            assert!(!reader.files()[0].required_for_reconstruction);
            reader.check().unwrap();
        }
    }

    #[cfg(unix)]
    #[test]
    fn same_size_replacement_with_preserved_mtime_invalidates_cached_bytes() {
        let (temp, mut reader) = reader();
        let reference = publish(&reader, "message", "one", b"before");
        let path = reader.resource_root.join("message/one");
        reader.read(&reference).unwrap();
        let modified = fs::metadata(&path).unwrap().modified().unwrap();
        let replacement = temp.path().join("replacement");
        fs::write(&replacement, b"after!").unwrap();
        File::options()
            .write(true)
            .open(&replacement)
            .unwrap()
            .set_modified(modified)
            .unwrap();
        fs::rename(replacement, path).unwrap();
        assert!(reader.read(&reference).is_err());
        assert!(reader.check().is_err());
    }
}
