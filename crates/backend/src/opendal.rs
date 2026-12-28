/// `OpenDAL` backend for rustic.
use std::{
    collections::BTreeMap,
    ffi::OsStr,
    str::FromStr,
    sync::{Arc, OnceLock},
    vec::IntoIter,
};

use bytes::Bytes;
use bytesize::ByteSize;
use http::{Request, Response, StatusCode};
use log::{error, trace, warn};
use opendal::{
    Buffer, Entry, Metadata,
    blocking::{Operator, StdReader},
    layers::{
        ConcurrentLimitLayer, HttpClientLayer, LoggingLayer, RetryEvent, RetryInterceptor,
        RetryLayer, ThrottleLayer,
    },
    options::{ListOptions, ReadOptions},
    raw::{HttpBody, HttpClient, HttpFetch},
};
use rayon::prelude::{IntoParallelIterator, ParallelIterator};
use tokio::runtime::Runtime;
use typed_path::UnixPathBuf;

use rustic_core::{
    ALL_FILE_TYPES, BytesList, ErrorKind, Excludes, FileType, Id, ReadBackend, ReadSource,
    ReadSourceEntry, ReadSourceOpen, RusticError, RusticResult, WriteBackend,
    repofile::{Node, NodeType},
};

use crate::reqwest::reqwest_client;

mod constants {
    /// Default number of retries
    pub(super) const DEFAULT_RETRY: usize = 5;
}

/// `OpenDALBackend` contains a wrapper around an blocking operator of the `OpenDAL` library.
#[derive(Clone, Debug)]
pub struct OpenDALBackend {
    operator: Operator,
}

fn runtime() -> &'static Runtime {
    static RUNTIME: OnceLock<Runtime> = OnceLock::new();
    RUNTIME.get_or_init(|| {
        tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .unwrap()
    })
}

/// Log `OpenDAL` retries as a single line using `Display`, not `Debug`.
///
/// `OpenDAL`'s default interceptor formats the error with `{:?}`, which dumps
/// the full context/source tree across many lines and fights progress/TUI
/// output.
#[derive(Clone, Copy, Debug)]
struct CompactRetryInterceptor;

impl RetryInterceptor for CompactRetryInterceptor {
    fn intercept(&self, event: RetryEvent<'_>) {
        warn!(
            "Error {err} at {duration:?}, retrying {op:?} (attempt {attempt})",
            err = event.err,
            duration = event.retry_after,
            op = event.op,
            attempt = event.attempt,
        );
    }
}

/// BackOtter: the HTTP client, which gives the answer 429 (too many requests)
/// as an error that [`RetryLayer`] tries again, for every service. In opendal
/// 0.57 azblob, azdls, azfile, oss and http don't (0.59 does), and a busy
/// server ended the command.
struct TryAgainLater(reqwest::Client);

impl HttpFetch for TryAgainLater {
    async fn fetch(&self, request: Request<Buffer>) -> opendal::Result<Response<HttpBody>> {
        let response = self.0.fetch(request).await?;
        if response.status() != StatusCode::TOO_MANY_REQUESTS {
            return Ok(response);
        }
        // What the server says about it, if that can be read.
        let body = response.into_body().to_buffer().await.unwrap_or_default();
        Err(opendal::Error::new(
            opendal::ErrorKind::RateLimited,
            format!("429: {}", String::from_utf8_lossy(&body.to_bytes())),
        )
        .set_temporary())
    }
}

/// BackOtter (RUSTSEC-2026-0271): whether `text`, sent to an FTP server,
/// would end the command it is in and start another. suppaftp 8, which
/// opendal 0.57 has, sends it as it is; suppaftp 10 refuses it.
fn breaks_the_line(text: &str) -> bool {
    text.contains(['\r', '\n'])
}

/// BackOtter: refuses the options in `options` that the service `scheme`
/// must not be given. opendal takes the scheme and the names in any case.
fn refuse_options(scheme: &str, options: &BTreeMap<String, String>) -> RusticResult<()> {
    let scheme = scheme.to_lowercase();
    for (option, value) in options {
        // Said without the value, which may be the password.
        if scheme == "ftp" && breaks_the_line(value) {
            return Err(RusticError::new(
                ErrorKind::InvalidInput,
                "The FTP option `{option}` has a line break in it. What follows would be an FTP command of its own.",
            )
            .attach_context("option", option.as_str()));
        }
        // New in opendal 0.58: 0.57 would ignore it.
        if scheme == "s3" && ["profile", "aws_profile"].contains(&&*option.to_lowercase()) {
            return Err(RusticError::new(
                ErrorKind::Unsupported,
                "This build has no S3 option `{option}`. Please set the environment variable AWS_PROFILE instead.",
            )
            .attach_context("option", option.as_str()));
        }
    }
    Ok(())
}

/// Throttling parameters
///
/// Note: Throttle implements [`FromStr`] to read it from something like "10kiB,10MB"
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Throttle {
    bandwidth: u32,
    burst: u32,
}

impl FromStr for Throttle {
    type Err = Box<RusticError>;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let mut values = s
            .split(',')
            .map(|s| {
                ByteSize::from_str(s.trim()).map_err(|err| {
                    RusticError::with_source(
                        ErrorKind::InvalidInput,
                        "Parsing ByteSize from throttle string `{string}` failed",
                        err,
                    )
                    .attach_context("string", s)
                })
            })
            .map(|b| -> RusticResult<u32> {
                let bytesize = b?.as_u64();
                bytesize.try_into().map_err(|err| {
                    RusticError::with_source(
                        ErrorKind::Internal,
                        "Converting ByteSize `{bytesize}` to u32 failed",
                        err,
                    )
                    .attach_context("bytesize", bytesize.to_string())
                })
            });

        let bandwidth = values
            .next()
            .transpose()?
            .ok_or_else(|| RusticError::new(ErrorKind::MissingInput, "No bandwidth given."))?;

        let burst = values
            .next()
            .transpose()?
            .ok_or_else(|| RusticError::new(ErrorKind::MissingInput, "No burst given."))?;

        Ok(Self { bandwidth, burst })
    }
}

impl OpenDALBackend {
    /// Create a new openDAL backend.
    ///
    /// # Arguments
    ///
    /// * `path` - The path to the `OpenDAL` backend.
    /// * `options` - Additional options for the `OpenDAL` backend.
    ///
    /// # Errors
    ///
    /// * If the path is not a valid `OpenDAL` path.
    ///
    /// # Returns
    ///
    /// A new `OpenDAL` backend.
    pub fn new(path: impl AsRef<str>, options: BTreeMap<String, String>) -> RusticResult<Self> {
        let max_retries = match options.get("retry").map(String::as_str) {
            Some("false" | "off") => 0,
            None | Some("default") => constants::DEFAULT_RETRY,
            Some(value) => usize::from_str(value).map_err(|err| {
                RusticError::with_source(
                    ErrorKind::InvalidInput,
                    "Parsing retry value `{value}` failed, the value must be a valid integer.",
                    err,
                )
                .attach_context("value", value.to_string())
            })?,
        };
        let connections = options
            .get("connections")
            .map(|c| {
                usize::from_str(c).map_err(|err| {
                    RusticError::with_source(
                        ErrorKind::InvalidInput,
                        "Parsing connections value `{value}` failed, the value must be a valid integer.",
                        err,
                    )
                    .attach_context("value", c)
                })
            })
            .transpose()?;

        let throttle = options
            .get("throttle")
            .map(|t| Throttle::from_str(t))
            .transpose()?;

        // opendal 0.57 (Rust 1.85, see Cargo.toml) takes the client in a layer
        let http_client = HttpClient::with(TryAgainLater(reqwest_client(&options)?));

        let scheme = path
            .as_ref()
            .split(':')
            .next()
            .unwrap_or_else(|| path.as_ref());

        refuse_options(scheme, &options)?;

        // BackOtter: opendal registers its services before main, in a static
        // that the linker leaves out where nothing else of that crate is used
        // (0.57 on macOS). Only the first call does anything.
        opendal::init_default_registry();
        let mut operator = opendal::Operator::via_iter(scheme, options)
            .map_err(|err| {
                RusticError::with_source(
                    ErrorKind::Backend,
                    "Creating Operator from path `{path}` failed. Please check the given schema and options.",
                    err,
                )
                .attach_context("path", path.as_ref().to_string())
                .attach_context("schema", scheme.to_string())
            })?
            .layer(HttpClientLayer::new(http_client))
            .layer(
                RetryLayer::new()
                    .with_max_times(max_retries)
                    .with_jitter()
                    .with_notify(CompactRetryInterceptor),
            );

        if let Some(Throttle { bandwidth, burst }) = throttle {
            operator = operator.layer(ThrottleLayer::new(bandwidth, burst));
        }

        if let Some(connections) = connections {
            operator = operator.layer(ConcurrentLimitLayer::new(connections));
        }

        let _guard = runtime().enter();
        let operator = Operator::new(operator.layer(LoggingLayer::default())).map_err(|err| {
            RusticError::with_source(
                ErrorKind::Backend,
                "Creating blocking Operator from path `{path}` failed.",
                err,
            )
            .attach_context("path", path.as_ref().to_string())
        })?;

        Ok(Self { operator })
    }

    /// Return a path for the given file type and id.
    ///
    /// # Arguments
    ///
    /// * `tpe` - The type of the file.
    /// * `id` - The id of the file.
    ///
    /// # Returns
    ///
    /// The path for the given file type and id.
    // Let's keep this for now, as it's being used in the trait implementations.
    #[allow(clippy::unused_self)]
    fn path(&self, tpe: FileType, id: &Id) -> String {
        let hex_id = id.to_hex();
        match tpe {
            FileType::Config => UnixPathBuf::from("config"),
            FileType::Pack => UnixPathBuf::from("data")
                .join(&hex_id[0..2])
                .join(&hex_id[..]),
            _ => UnixPathBuf::from(tpe.dirname()).join(&hex_id[..]),
        }
        .to_string()
    }

    /// Turn this `OpenDALBackend into a ReadSource`
    ///
    /// # Arguments
    /// * `excludes` - The exclude patterns to apply
    ///
    /// # Errors
    /// If listing fails or exclude patterns cannot be compiled
    pub fn as_source(self, excludes: &Excludes) -> RusticResult<OpenDALReadSource> {
        let list_options = ListOptions {
            recursive: true,
            ..Default::default()
        };
        // openDAL lister may entries in random order; hence we collect and sort them here.
        // This also allows to handle listing errors directly
        let mut entries: Vec<_> = self
            .operator
            .lister_options("", list_options)
            .map_err(|err| {
                RusticError::with_source(ErrorKind::Backend, "Error listong openDAL source.", err)
            })?
            .filter_map(|entry| {
                // Ignore not needed root path
                if entry.as_ref().is_ok_and(|e| e.path() == "/") {
                    return None;
                }
                entry
                    .inspect_err(|err| warn!("ignoring error on openDAL entry: {err}"))
                    .ok()
            })
            .collect();
        entries.sort_unstable_by(|e1, e2| e1.path().cmp(e2.path()));

        if !excludes.is_empty() {
            let matcher = excludes.as_override()?;
            let mut ignoring: Option<String> = None;

            entries.retain(|e| {
                let path = "/".to_string() + e.path().trim_matches('/');
                let is_dir = e.metadata().is_dir();

                if let Some(prefix) = &ignoring {
                    if path.starts_with(prefix) {
                        return false;
                    }
                    ignoring = None;
                }

                if matcher.matched(&path, is_dir).is_ignore() {
                    {
                        if is_dir {
                            ignoring = Some(path + "/");
                        }
                        false
                    }
                } else {
                    true
                }
            });
        }

        Ok(OpenDALReadSource {
            entries,
            be: Arc::new(self),
        })
    }
}

/// BackOtter: what `list` and `list_with_size` list.
impl OpenDALBackend {
    /// The files in the folder of `tpe` and in those below it: all of them, or
    /// an error; none if it isn't there.
    ///
    /// A service that can't list recursively is listed folder by folder here.
    /// opendal would do that by itself, but 0.57 leaves out a folder that it
    /// may not read, with only a line in the log.
    fn files(&self, tpe: FileType) -> RusticResult<Vec<Entry>> {
        let options = ListOptions {
            recursive: self.operator.info().native_capability().list_with_recursive,
            ..Default::default()
        };
        let mut folders = vec![tpe.dirname().to_string() + "/"];
        let mut files = Vec::new();
        while let Some(folder) = folders.pop() {
            let lister = match self.operator.lister_options(&folder, options.clone()) {
                Err(err) if err.kind() == opendal::ErrorKind::NotFound => continue,
                lister => lister.map_err(|err| {
                    RusticError::with_source(ErrorKind::Backend, "Listing failed for `{type}`", err)
                        .attach_context("type", tpe.to_string())
                })?,
            };
            let mut begun = false;
            for entry in lister {
                // An error ends opendal's listing. So "not found" is the
                // folder, if it comes first; a file that goes meanwhile is
                // left out by opendal.
                let entry = match listed(entry, tpe) {
                    Some(entry) => entry?,
                    None if !begun => break,
                    None => {
                        return Err(RusticError::new(
                            ErrorKind::Backend,
                            "Listing `{type}` broke off: the rest was not found.",
                        )
                        .attach_context("type", tpe.to_string()));
                    }
                };
                begun = true;
                let path = entry.path();
                if entry.metadata().is_file() {
                    files.push(entry);
                } else if entry.metadata().is_dir()
                    && !options.recursive
                    // not the folder itself, which some services give too
                    && path != folder
                {
                    folders.push(path.to_string());
                }
            }
        }
        Ok(files)
    }
}

/// One entry of a listing: `None` where it is not there, and the error
/// otherwise, so a listing that could not be read whole, such as a refused
/// or failed page, fails rather than coming back short
/// (rustic-rs/rustic_core#682).
fn listed(entry: opendal::Result<Entry>, tpe: FileType) -> Option<RusticResult<Entry>> {
    match entry {
        Ok(entry) => Some(Ok(entry)),
        Err(err) if err.kind() == opendal::ErrorKind::NotFound => None,
        Err(err) => Some(Err(RusticError::with_source(
            ErrorKind::Backend,
            "Listing `{type}` failed.",
            err,
        )
        .attach_context("type", tpe.to_string()))),
    }
}

impl ReadBackend for OpenDALBackend {
    /// Returns the location of the backend.
    ///
    /// This is `opendal:<scheme>:<name>` (e.g., `opendal:gdrive:` for Google Drive).
    fn location(&self) -> String {
        let info = self.operator.info();
        format!("opendal:{}:{}", info.scheme(), info.name())
    }

    /// Lists all files of the given type.
    ///
    /// # Arguments
    ///
    /// * `tpe` - The type of the files to list.
    ///
    /// # Notes
    ///
    /// If the file type is `FileType::Config`, this will return a list with a single default id.
    fn list(&self, tpe: FileType) -> RusticResult<Vec<Id>> {
        trace!("listing tpe: {tpe:?}");
        if tpe == FileType::Config {
            return Ok(if config_exists(self.operator.exists("config"))? {
                vec![Id::default()]
            } else {
                Vec::new()
            });
        }

        Ok(self
            .files(tpe)?
            .iter()
            .filter_map(|entry| Id::parse_some(entry.name(), tpe))
            .collect())
    }

    /// Lists all files with their size of the given type.
    ///
    /// # Arguments
    ///
    /// * `tpe` - The type of the files to list.
    ///
    fn list_with_size(&self, tpe: FileType) -> RusticResult<Vec<(Id, u32)>> {
        fn length(entry: &Metadata, file_name: &str, tpe: FileType) -> Option<u32> {
            let length = entry.content_length();
            length.try_into().inspect_err(|err| {
                    error!("Failed to convert file length {length} of {file_name} to u32 while listing {tpe}: {err}");
                }).ok()
        }

        trace!("listing tpe: {tpe:?}");
        if tpe == FileType::Config {
            return match self.operator.stat("config") {
                Ok(meta) => Ok(vec![(Id::default(), length(&meta, "config", tpe).unwrap_or_default())]),
                Err(err) if err.kind() == opendal::ErrorKind::NotFound => Ok(Vec::new()),
                Err(err) => Err(err).map_err(|err|
                    RusticError::with_source(
                        ErrorKind::Backend,
                        "Getting Metadata of type `{type}` failed in the backend. Please check if `{type}` exists.",
                        err,
                    )
                    .attach_context("type", tpe.to_string())
                ),
            };
        }

        Ok(self
            .files(tpe)?
            .iter()
            .filter_map(|entry| {
                let name = entry.name();
                let id = Id::parse_some(name, tpe)?;
                let length = length(entry.metadata(), name, tpe)?;
                Some((id, length))
            })
            .collect())
    }

    fn read_full(&self, tpe: FileType, id: &Id) -> RusticResult<Bytes> {
        trace!("reading tpe: {tpe:?}, id: {id}");

        let path = self.path(tpe, id);
        Ok(self
            .operator
            .read(&path)
            .map_err(|err|
                RusticError::with_source(
                    ErrorKind::Backend,
                    "Reading file `{path}` failed in the backend. Please check if the given path is correct.",
                    err,
                )
                .attach_context("path", path)
                .attach_context("type", tpe.to_string())
                .attach_context("id", id.to_string())
            )?
            .to_bytes())
    }

    fn read_partial(
        &self,
        tpe: FileType,
        id: &Id,
        _cacheable: bool,
        offset: u32,
        length: u32,
    ) -> RusticResult<Bytes> {
        trace!("reading tpe: {tpe:?}, id: {id}, offset: {offset}, length: {length}");
        let range = u64::from(offset)..u64::from(offset + length);
        let path = self.path(tpe, id);
        let read_options = ReadOptions {
            range: range.into(),
            ..Default::default()
        };

        Ok(self
            .operator
            .read_options(&path, read_options)
            .map_err(|err|
                RusticError::with_source(
                    ErrorKind::Backend,
                    "Partially reading file `{path}` failed in the backend. Please check if the given path is correct.",
                    err,
                )
                .attach_context("path", path)
                .attach_context("type", tpe.to_string())
                .attach_context("id", id.to_string())
                .attach_context("offset", offset.to_string())
                .attach_context("length", length.to_string())
            )?
            .to_bytes())
    }

    fn warmup_path(&self, tpe: FileType, id: &Id) -> String {
        // OpenDAL normalizes roots to format `/path/` (with leading and trailing slashes)
        // or just `/` for the storage root. We strip these slashes to get the root prefix
        // and prepend it to the relative path for the warm-up command.
        // This ensures warm-up commands receive the full S3 object key like
        // `rustic/data/03/03dc1178...` instead of just `data/03/03dc1178...`
        let root = self.operator.info().root();
        let root = root.trim_matches('/');
        let relative_path = self.path(tpe, id);

        if root.is_empty() {
            relative_path
        } else {
            format!("{root}/{relative_path}")
        }
    }
}

impl WriteBackend for OpenDALBackend {
    /// Create a repository on the backend.
    fn create(&self) -> RusticResult<()> {
        trace!("creating repo at {:?}", self.location());

        for tpe in ALL_FILE_TYPES {
            let path = tpe.dirname().to_string() + "/";
            self.operator
                .create_dir(&path)
                .map_err(|err|
                    RusticError::with_source(
                        ErrorKind::Backend,
                        "Creating directory `{path}` failed in the backend `{location}`. Please check if the given path is correct.",
                        err,
                    )
                    .attach_context("path", path)
                    .attach_context("location", self.location())
                    .attach_context("type", tpe.to_string())
                )?;
        }
        // creating 256 dirs can be slow on remote backends, hence we parallelize it.
        (0u8..=255)
            .into_par_iter()
            .try_for_each(|i| {
                let path = UnixPathBuf::from("data")
                        .join(hex::encode([i]))
                        .to_string_lossy()
                        .to_string()
                        + "/";

                self.operator.create_dir(&path).map_err(|err|
                    RusticError::with_source(
                        ErrorKind::Backend,
                        "Creating directory `{path}` failed in the backend `{location}`. Please check if the given path is correct.",
                        err,
                    )
                    .attach_context("path", path)
                    .attach_context("location", self.location())
                )
            })?;

        Ok(())
    }

    /// Write the given bytes to the given file.
    ///
    /// # Arguments
    ///
    /// * `tpe` - The type of the file.
    /// * `id` - The id of the file.
    /// * `cacheable` - Whether the file is cacheable.
    /// * `buf` - The bytes to write.
    fn write_bytes(
        &self,
        tpe: FileType,
        id: &Id,
        _cacheable: bool,
        content: BytesList,
    ) -> RusticResult<()> {
        trace!("writing tpe: {tpe:?}, id: {id}");
        let filename = self.path(tpe, id);
        _ = self.operator.write(&filename, content.into_vec()).map_err(|err| {
            RusticError::with_source(
                ErrorKind::Backend,
                "Writing file `{path}` failed in the backend. Please check if the given path is correct.",
                err,
            )
            .attach_context("path", filename)
            .attach_context("type", tpe.to_string())
            .attach_context("id", id.to_string())
        })?;

        Ok(())
    }

    /// Remove the given file.
    ///
    /// # Arguments
    ///
    /// * `tpe` - The type of the file.
    /// * `id` - The id of the file.
    /// * `cacheable` - Whether the file is cacheable.
    fn remove(&self, tpe: FileType, id: &Id, _cacheable: bool) -> RusticResult<()> {
        trace!("removing tpe: {tpe:?}, id: {id}");
        let filename = self.path(tpe, id);
        self.operator.delete(&filename).map_err(|err| {
            RusticError::with_source(
                ErrorKind::Backend,
                "Deleting file `{path}` failed in the backend. Please check if the given path is correct.",
                err,
            )
            .attach_context("path", filename)
            .attach_context("type", tpe.to_string())
            .attach_context("id", id.to_string())
        })?;
        Ok(())
    }
}

/// Maps the result of checking for the repository config file.
///
/// Only a missing config file means that no repository exists yet. Other
/// backend errors (authentication, transport, permission, ...) must be
/// propagated instead of being reported as an absent config file.
fn config_exists(result: opendal::Result<bool>) -> RusticResult<bool> {
    match result {
        Ok(exists) => Ok(exists),
        // Some backends report a missing object as an error instead of
        // returning `Ok(false)`.
        Err(err) if err.kind() == opendal::ErrorKind::NotFound => Ok(false),
        Err(err) => Err(RusticError::with_source(
            ErrorKind::Backend,
            "Checking for the presence of `config` in the backend failed.",
            err,
        )
        .ask_report()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyhow::Result;
    use rstest::rstest;
    use serde::Deserialize;
    use std::{
        error::Error,
        fs,
        io::{BufRead, BufReader, Read, Write},
        net::TcpListener,
        path::PathBuf,
        sync::atomic::{AtomicUsize, Ordering},
        thread,
        time::{Duration, Instant},
    };

    #[rstest]
    #[case("10kB,10MB", Throttle{bandwidth:10_000, burst:10_000_000})]
    #[case("10 kB,10  MB", Throttle{bandwidth:10_000, burst:10_000_000})]
    #[case("10kB, 10MB", Throttle{bandwidth:10_000, burst:10_000_000})]
    #[case(" 10kB,   10MB", Throttle{bandwidth:10_000, burst:10_000_000})]
    #[case("10kiB,10MiB", Throttle{bandwidth:10_240, burst:10_485_760})]
    fn correct_throttle(#[case] input: &str, #[case] expected: Throttle) {
        assert_eq!(Throttle::from_str(input).unwrap(), expected);
    }

    #[rstest]
    #[case("")]
    #[case("10kiB")]
    #[case("no_number,10MiB")]
    #[case("10kB;10MB")]
    fn invalid_throttle(#[case] input: &str) {
        assert!(Throttle::from_str(input).is_err());
    }

    #[rstest]
    #[case(Ok(true), true)]
    #[case(Ok(false), false)]
    #[case(
        Err(opendal::Error::new(opendal::ErrorKind::NotFound, "not found")),
        false
    )]
    fn config_exists_only_treats_not_found_as_absent(
        #[case] result: opendal::Result<bool>,
        #[case] expected: bool,
    ) {
        assert_eq!(config_exists(result).unwrap(), expected);
    }

    #[test]
    fn a_listing_entry_error_fails_unless_not_found() {
        let not_found = listed(
            Err(opendal::Error::new(opendal::ErrorKind::NotFound, "gone")),
            FileType::Snapshot,
        );
        let refused = listed(
            Err(opendal::Error::new(
                opendal::ErrorKind::PermissionDenied,
                "AccessDenied",
            )),
            FileType::Snapshot,
        );
        assert!(not_found.is_none());
        assert!(refused.is_some_and(|entry| entry.is_err()));
    }

    #[test]
    fn config_exists_propagates_backend_errors() {
        let err = config_exists(Err(opendal::Error::new(
            opendal::ErrorKind::Unexpected,
            "b2_authorize_account failed",
        )))
        .unwrap_err();

        assert!(
            err.to_string()
                .contains("Checking for the presence of `config` in the backend failed.")
        );
        assert!(
            err.source()
                .is_some_and(|source| source.to_string().contains("b2_authorize_account failed"))
        );
    }

    #[rstest]
    fn new_opendal_backend(
        #[files("tests/fixtures/opendal/*.toml")] test_case: PathBuf,
    ) -> Result<()> {
        #[derive(Deserialize)]
        struct TestCase {
            path: String,
            options: BTreeMap<String, String>,
        }

        let test: TestCase = toml::from_str(&fs::read_to_string(test_case)?)?;

        _ = OpenDALBackend::new(test.path, test.options)?;
        Ok(())
    }

    /// Test `warmup_path` includes root prefix when root is configured
    #[rstest]
    #[case("s3_aws", "path/to/repo/data/")] // root = "/path/to/repo"
    #[case("s3_idrive", "data/")] // root = "/"
    fn test_warmup_path_respects_root(
        #[case] fixture: &str,
        #[case] expected_prefix: &str,
    ) -> Result<()> {
        #[derive(Deserialize)]
        struct TestCase {
            path: String,
            options: BTreeMap<String, String>,
        }

        let fixture_path = PathBuf::from(format!("tests/fixtures/opendal/{fixture}.toml"));
        let test: TestCase = toml::from_str(&fs::read_to_string(fixture_path)?)?;
        let backend = OpenDALBackend::new(test.path, test.options)?;

        let id: Id = "03dc1178e4e54f69beaf35dd9d4256a5a600e9fa3452b9db80bd649938923e67".parse()?;
        let path = backend.warmup_path(FileType::Pack, &id);

        assert!(
            path.starts_with(expected_prefix),
            "warmup_path should start with '{expected_prefix}', got: {path}"
        );
        // Verify no double slashes
        assert!(
            !path.contains("//"),
            "warmup_path should not contain double slashes: {path}"
        );

        Ok(())
    }

    /// BackOtter: an option that opendal 0.57 would ignore is refused, in
    /// any case: opendal takes the scheme and the names of options so.
    #[test]
    fn s3_profile_is_refused() {
        let options = |option: &str| {
            [("bucket", "b"), ("region", "r"), (option, "p")]
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .into()
        };
        assert!(OpenDALBackend::new("s3", options("root")).is_ok());
        assert!(OpenDALBackend::new("S3", options("Root")).is_ok());
        for (scheme, option) in [
            ("s3", "profile"),
            ("s3", "aws_profile"),
            ("s3", "Profile"),
            ("S3:", "AWS_Profile"),
        ] {
            let err = OpenDALBackend::new(scheme, options(option)).unwrap_err();
            assert!(err.to_string().contains("AWS_PROFILE"), "{err}");
        }
    }

    /// BackOtter (RUSTSEC-2026-0271): no option starts an FTP command of its
    /// own, and the error doesn't show the password.
    #[test]
    fn an_ftp_option_with_a_line_break_is_refused() {
        let ftp = |scheme: &str, option: &str, value: &str| {
            let options = options([("endpoint", "ftp://127.0.0.1:1"), (option, value)]);
            OpenDALBackend::new(scheme, options)
        };
        assert!(ftp("ftp", "password", "secret, with spaces").is_ok());
        for (scheme, option) in [
            ("ftp", "root"),
            ("ftp", "user"),
            ("ftp", "password"),
            ("FTP", "PassWord"),
        ] {
            for value in [
                "secret\r\nDELE x",
                "secret\nDELE x",
                "secret\rDELE x",
                "secret\n",
            ] {
                let err = ftp(scheme, option, value).unwrap_err().to_string();
                assert!(err.contains("line break") && err.contains(option), "{err}");
                assert!(!err.contains("secret") && !err.contains("DELE"), "{err}");
            }
        }
        // Elsewhere a line break is no command.
        let memory = options([("root", "a\nb")]);
        assert!(OpenDALBackend::new("memory", memory).is_ok());
    }

    /// BackOtter (RUSTSEC-2026-0271): nor does the name of a file that a
    /// backup reads over FTP. Nothing is sent, so no server is needed.
    #[test]
    fn an_ftp_name_with_a_line_break_is_not_opened() {
        let options = options([("endpoint", "ftp://127.0.0.1:1"), ("retry", "off")]);
        let backend = Arc::new(OpenDALBackend::new("ftp", options).unwrap());
        let open = |name: &str| OpenFile(backend.clone(), name.to_string()).open();
        let err = open("a\rDELE b").err().unwrap().to_string();
        assert!(err.contains("line break"), "{err}");
        let err = open("a").err().unwrap().to_string();
        assert!(!err.contains("line break"), "{err}");
    }

    /// BackOtter (RUSTSEC-2026-0194, -0195): a server's XML can't keep the
    /// CPU busy (80,000 attributes on one tag took 12 s, four times as many
    /// 16 times as long) nor take memory without a limit (namespaces). Fixed
    /// in `vendor/quick-xml`.
    #[test]
    fn a_servers_xml_costs_what_its_size_does() {
        let id = Id::random();
        let list = |attributes: String| {
            let page = azblob_page(&id, "");
            let tag = format!("<EnumerationResults {attributes}>");
            let (url, _) = server(vec![(200, page.replace("<EnumerationResults>", &tag))]);
            azblob(&url, "off").list(FileType::Snapshot)
        };
        let start = Instant::now();
        let many = (0..320_000).map(|i| format!("a{i}='' ")).collect();
        assert_eq!(list(many).unwrap(), [id]);
        assert!(start.elapsed() < Duration::from_secs(20));

        let namespaces = |n| (0..n).map(|i| format!("xmlns:n{i}='' ")).collect();
        assert_eq!(list(namespaces(256)).unwrap(), [id]);
        let err = list(namespaces(257)).unwrap_err().to_string();
        assert!(err.contains("namespace"), "{err}");
    }

    /// BackOtter: every service that Cargo.toml turns on is there. Most want
    /// options, and say so; one left out has no such scheme.
    #[test]
    fn every_service_is_registered() {
        let mut schemes = vec![
            "azblob",
            "azdls",
            "azfile",
            "b2",
            "cos",
            "dropbox",
            "fs",
            "ftp",
            "gcs",
            "gdrive",
            "ghac",
            "http",
            "ipmfs",
            "memory",
            "obs",
            "onedrive",
            "oss",
            "pcloud",
            "s3",
            "swift",
            "webdav",
            "webhdfs",
            "yandex-disk",
        ];
        #[cfg(not(windows))]
        schemes.push("sftp");
        let unknown = OpenDALBackend::new("no-such-scheme", BTreeMap::new()).unwrap_err();
        assert!(unknown.to_string().contains("not registered"), "{unknown}");
        for scheme in schemes {
            if let Err(err) = OpenDALBackend::new(scheme, BTreeMap::new()) {
                let err = err.to_string();
                assert!(!err.contains("not registered"), "{scheme}: {err}");
            }
        }
    }

    /// BackOtter: a server on this machine that gives `answers`, one per
    /// connection, and the last one again after that; and how many it gave.
    fn server(answers: Vec<(u16, String)>) -> (String, Arc<AtomicUsize>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let given = Arc::new(AtomicUsize::new(0));
        let count = given.clone();
        _ = thread::spawn(move || {
            for stream in listener.incoming() {
                let mut stream = BufReader::new(stream.unwrap());
                let mut length = 0;
                let mut line = String::new();
                while stream.read_line(&mut line).unwrap() > 2 {
                    if let Some(l) = line.to_lowercase().strip_prefix("content-length:") {
                        length = l.trim().parse().unwrap();
                    }
                    line.clear();
                }
                _ = std::io::copy(&mut (&mut stream).take(length), &mut std::io::sink());
                let n = count.fetch_add(1, Ordering::SeqCst);
                let (status, body) = &answers[n.min(answers.len() - 1)];
                write!(
                    stream.get_mut(),
                    "HTTP/1.1 {status} X\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                )
                .unwrap();
            }
        });
        (url, given)
    }

    fn options<const N: usize>(options: [(&str, &str); N]) -> BTreeMap<String, String> {
        options.map(|(k, v)| (k.to_string(), v.to_string())).into()
    }

    fn azblob(url: &str, retry: &str) -> OpenDALBackend {
        let options = options([
            ("endpoint", url),
            ("container", "c"),
            ("account_name", "a"),
            ("account_key", "a2V5"),
            ("retry", retry),
        ]);
        OpenDALBackend::new("azblob", options).unwrap()
    }

    /// A page of an Azure listing with the snapshot `id`, and more to come
    /// if `next`.
    fn azblob_page(id: &Id, next: &str) -> String {
        format!(
            "<?xml version=\"1.0\"?><EnumerationResults><Blobs><Blob><Name>snapshots/{}</Name>\
             <Properties><Last-Modified>Mon, 28 Dec 2026 10:00:00 GMT</Last-Modified>\
             <Content-Length>7</Content-Length></Properties></Blob></Blobs>\
             <NextMarker>{next}</NextMarker></EnumerationResults>",
            id.to_hex().as_str()
        )
    }

    /// BackOtter: a listing whose second page fails is an error, not the
    /// first page: `prune` would take the rest for deleted.
    #[test]
    fn a_listing_that_breaks_off_is_an_error() {
        let id = Id::random();
        let (url, _) = server(vec![(200, azblob_page(&id, ""))]);
        let whole = azblob(&url, "off");
        assert_eq!(whole.list(FileType::Snapshot).unwrap(), [id]);
        assert_eq!(whole.list_with_size(FileType::Snapshot).unwrap(), [(id, 7)]);

        let first = (200, azblob_page(&id, "more"));
        let (url, _) = server(vec![first.clone(), (403, String::new())]);
        let listed = azblob(&url, "off").list(FileType::Snapshot);
        assert!(listed.is_err(), "got {listed:?}");
        let (url, _) = server(vec![first, (403, String::new())]);
        let listed = azblob(&url, "off").list_with_size(FileType::Snapshot);
        assert!(listed.is_err(), "got {listed:?}");
    }

    /// BackOtter: a `WebDAV` answer that opendal can't read (0.57: two
    /// `propstat` for one entry) is an error; a folder that isn't there has
    /// no entries.
    #[test]
    fn a_webdav_listing_is_whole_or_an_error() {
        let propstat = |status: &str| {
            format!(
                "<D:propstat><D:prop><D:getlastmodified>Mon, 28 Dec 2026 10:00:00 GMT\
                 </D:getlastmodified><D:resourcetype/></D:prop>\
                 <D:status>HTTP/1.1 {status}</D:status></D:propstat>"
            )
        };
        let twice = format!(
            "<?xml version=\"1.0\"?><D:multistatus xmlns:D=\"DAV:\"><D:response>\
             <D:href>/snapshots/{}</D:href>{}{}</D:response></D:multistatus>",
            Id::random().to_hex().as_str(),
            propstat("200 OK"),
            propstat("404 Not Found"),
        );
        let list = |answer| {
            let (url, _) = server(vec![answer]);
            let options = options([("endpoint", &url), ("retry", "off")]);
            let backend = OpenDALBackend::new("webdav", options).unwrap();
            (
                backend.list(FileType::Snapshot),
                backend.list_with_size(FileType::Snapshot),
            )
        };
        let (listed, sized) = list((207, twice));
        assert!(listed.is_err(), "got {listed:?}");
        assert!(sized.is_err(), "got {sized:?}");
        let (listed, sized) = list((404, String::new()));
        assert_eq!(listed.unwrap(), []);
        assert_eq!(sized.unwrap(), []);
    }

    /// BackOtter: 429 is tried again, as often as `retry` says.
    #[test]
    fn too_many_requests_is_tried_again() {
        let id = Id::random();
        let page = (200, azblob_page(&id, ""));
        let busy = (429, "busy".to_string());
        let (url, given) = server(vec![busy.clone(), page]);
        let listed = azblob(&url, "default").list(FileType::Snapshot);
        assert_eq!(listed.unwrap(), [id]);
        assert_eq!(given.load(Ordering::SeqCst), 2);
        // Every operation, not only a listing.
        let (url, given) = server(vec![busy.clone(), (200, "contents".to_string())]);
        let read = azblob(&url, "default").read_full(FileType::Snapshot, &id);
        assert_eq!(read.unwrap(), "contents");
        assert!(given.load(Ordering::SeqCst) >= 2);

        let (url, given) = server(vec![busy]);
        let err = azblob(&url, "off").list(FileType::Snapshot).unwrap_err();
        assert!(err.to_string().contains("busy"), "{err}");
        assert_eq!(given.load(Ordering::SeqCst), 1);
    }

    /// BackOtter: a folder that may not be read is an error, though opendal
    /// 0.57's own recursion leaves it out: `prune` would take every pack for unused.
    #[cfg(unix)]
    #[test]
    fn a_folder_that_may_not_be_read_is_an_error() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("rustic-opendal-refused-{}", Id::random()));
        let root = dir.to_str().unwrap();
        let backend = OpenDALBackend::new("fs", options([("root", root)])).unwrap();
        backend.create().unwrap();
        for (tpe, folder) in [
            (FileType::Snapshot, "snapshots"),
            (FileType::Pack, "data/ab"),
        ] {
            let folder = dir.join(folder);
            fs::set_permissions(&folder, fs::Permissions::from_mode(0o000)).unwrap();
            // root may read it all the same
            let refused = fs::read_dir(&folder).is_err();
            let (listed, sized) = (backend.list(tpe), backend.list_with_size(tpe));
            fs::set_permissions(&folder, fs::Permissions::from_mode(0o755)).unwrap();
            assert_eq!(listed.is_err(), refused, "got {listed:?}");
            assert_eq!(sized.is_err(), refused, "got {sized:?}");
        }
        fs::remove_dir_all(&dir).unwrap();
    }

    /// BackOtter: "not found" is a folder that isn't there, but the end of a
    /// listing that had begun is an error.
    #[test]
    fn a_page_that_is_not_there_is_an_error() {
        let id = Id::random();
        let (url, _) = server(vec![(200, azblob_page(&id, "more")), (404, String::new())]);
        let listed = azblob(&url, "off").list(FileType::Snapshot);
        assert!(listed.is_err(), "got {listed:?}");
        let (url, _) = server(vec![(404, String::new())]);
        let listed = azblob(&url, "off").list(FileType::Snapshot);
        assert_eq!(listed.unwrap(), []);
    }

    /// BackOtter: packs are found in all their folders, and what isn't one is
    /// left out.
    #[test]
    fn packs_are_listed_in_every_folder() {
        let dir = std::env::temp_dir().join(format!("rustic-opendal-packs-{}", Id::random()));
        let root = dir.to_str().unwrap();
        let backend = OpenDALBackend::new("fs", options([("root", root)])).unwrap();
        assert_eq!(backend.list(FileType::Pack).unwrap(), []);
        backend.create().unwrap();
        assert_eq!(backend.list(FileType::Pack).unwrap(), []);
        let mut packs: Vec<_> = (0u32..20).map(|n| (Id::random(), n)).collect();
        for (id, n) in &packs {
            let contents = Bytes::from(vec![0; *n as usize]);
            backend
                .write_bytes(FileType::Pack, id, false, contents.into())
                .unwrap();
        }
        fs::write(dir.join("data/note"), "no pack").unwrap();
        let (mut listed, mut sized) = (
            backend.list(FileType::Pack).unwrap(),
            backend.list_with_size(FileType::Pack).unwrap(),
        );
        let snapshots = backend.list(FileType::Snapshot);
        fs::remove_dir_all(&dir).unwrap();
        packs.sort_unstable();
        listed.sort_unstable();
        sized.sort_unstable();
        assert_eq!(listed, packs.iter().map(|(id, _)| *id).collect::<Vec<_>>());
        assert_eq!(sized, packs);
        assert_eq!(snapshots.unwrap(), []);
    }

    #[test]
    fn opendal_error_display_is_single_line() {
        let err = opendal::Error::new(opendal::ErrorKind::Unexpected, "send http request")
            .with_operation("read")
            .with_context("url", "https://example.com/index/abc")
            .set_source(std::io::Error::other(
                "connection closed before message completed",
            ));

        let display = err.to_string();
        let debug = format!("{err:?}");
        assert!(
            !display.contains('\n'),
            "Display should be one line, got: {display:?}"
        );
        assert!(
            debug.contains("Context:"),
            "Debug should dump context, got: {debug}"
        );
    }
}

#[derive(Debug)]
/// Describes an open file from the local backend.
pub struct OpenFile(Arc<OpenDALBackend>, String);

impl ReadSourceOpen for OpenFile {
    type Reader = StdReader;

    /// Open the file from the local backend.
    ///
    /// # Returns
    ///
    /// The read handle to the file from the local backend.
    ///
    /// # Errors
    ///
    /// * If the file could not be opened.
    fn open(self) -> RusticResult<Self::Reader> {
        let path = self.1;
        if breaks_the_line(&path) && self.0.operator.info().scheme() == "ftp" {
            return Err(RusticError::new(
                ErrorKind::InvalidInput,
                "Refused to open `{path}` over FTP: its name has a line break in it. What follows would be an FTP command of its own.",
            )
            .attach_context("path", path.escape_debug().to_string()));
        }

        let reader = || self.0.operator.reader(&path)?.into_std_read(..);

        let reader = reader()
        .map_err(|err| {
            RusticError::with_source(
                ErrorKind::InputOutput,
                "Failed to open file at `{path}`. Please make sure the file exists and is accessible.",
                err,
            )
            .attach_context("path", path)
        })?;
        Ok(reader)
    }
}

// Walk doesn't implement Debug
#[allow(missing_debug_implementations)]
/// A Lister for a `OpenDALSource`
pub struct OpenDALLister(IntoIter<Entry>, Arc<OpenDALBackend>);

impl Iterator for OpenDALLister {
    type Item = RusticResult<ReadSourceEntry<OpenFile>>;

    fn next(&mut self) -> Option<Self::Item> {
        Ok(self.0.next().map(|e| {
            let path = e.path();
            // strip "/" suffix from dirs
            let path = path.strip_suffix('/').unwrap_or(path);
            let name = OsStr::new(e.name());
            let metadata = e.metadata();
            let node_type = if metadata.is_dir() {
                NodeType::Dir
            } else {
                NodeType::File
            };
            let meta = rustic_core::repofile::Metadata {
                mtime: metadata
                    .last_modified()
                    .map(opendal::raw::Timestamp::into_inner),
                size: metadata.content_length(),
                ..Default::default()
            };
            let node = Node::new_node(name, node_type, meta);
            let open = Some(OpenFile(self.1.clone(), path.to_string()));
            ReadSourceEntry {
                path: path.into(),
                node,
                open,
            }
        }))
        .transpose()
    }
}

#[allow(missing_debug_implementations)]
/// A source to backup using openDAL for the access
pub struct OpenDALReadSource {
    entries: Vec<Entry>,
    be: Arc<OpenDALBackend>,
}

impl ReadSource for OpenDALReadSource {
    type Open = OpenFile;
    type Iter = OpenDALLister;
    /// Returns the size of the source.
    fn size(&self) -> RusticResult<Option<u64>> {
        let size = self
            .entries
            .iter()
            .map(|e| e.metadata().content_length())
            .sum();
        Ok(Some(size))
    }
    fn entries(&self) -> Self::Iter {
        OpenDALLister(self.entries.clone().into_iter(), self.be.clone())
    }
}
