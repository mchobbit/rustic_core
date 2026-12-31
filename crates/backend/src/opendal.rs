/// `OpenDAL` backend for rustic.
use std::{
    collections::BTreeMap,
    ffi::OsStr,
    str::FromStr,
    sync::{Arc, OnceLock},
    time::SystemTime,
    vec::IntoIter,
};

use backon::{BlockingRetryable, ExponentialBuilder};
use bytes::Bytes;
use bytesize::ByteSize;
use http::{Request, Response, StatusCode};
use log::{error, trace, warn};
use opendal::{
    Buffer, Entry, HttpBody, HttpTransport, HttpTransporter, Metadata, OperationContext,
    blocking::{Operator, StdReader},
    layers::{
        ConcurrentLimitLayer, LoggingLayer, RetryEvent, RetryInterceptor, RetryLayer, ThrottleLayer,
    },
    options::{ListOptions, ReadOptions},
    raw::get_parent,
};
use opendal_http_transport_reqwest::ReqwestTransport;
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
    /// BackOtter: `operator` without [`RetryLayer`], for listings.
    lister: Operator,
    /// BackOtter: how often a listing is started again.
    max_retries: usize,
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
/// as an error that is tried again, for every service. opendal 0.59.5 doesn't
/// for webdav, onedrive, gdrive, swift, cos, obs, pcloud, yandex-disk, webhdfs
/// and ipmfs, and a busy server ended the command.
struct TryAgainLater(ReqwestTransport);

impl HttpTransport for TryAgainLater {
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

        let client = reqwest_client(&options)?;
        let http_transport = HttpTransporter::new(TryAgainLater(ReqwestTransport::new(client)));
        let operation_context = OperationContext::new().with_http_transport(http_transport);

        let scheme = path
            .as_ref()
            .split(':')
            .next()
            .unwrap_or_else(|| path.as_ref());

        let operator = opendal::Operator::via_iter(scheme, options)
            .map_err(|err| {
                RusticError::with_source(
                    ErrorKind::Backend,
                    "Creating Operator from path `{path}` failed. Please check the given schema and options.",
                    err,
                )
                .attach_context("path", path.as_ref().to_string())
                .attach_context("schema", scheme.to_string())
            })?.with_context(operation_context);

        Self::with_layers(operator, max_retries, throttle, connections).map_err(|err| {
            RusticError::with_source(
                ErrorKind::Backend,
                "Creating blocking Operator from path `{path}` failed.",
                err,
            )
            .attach_context("path", path.as_ref().to_string())
        })
    }

    /// BackOtter: the backend that uses `operator`, with the layers for the
    /// options of `new`.
    fn with_layers(
        operator: opendal::Operator,
        max_retries: usize,
        throttle: Option<Throttle>,
        connections: Option<usize>,
    ) -> opendal::Result<Self> {
        let limit = connections.map(ConcurrentLimitLayer::new);
        let blocking = |mut operator: opendal::Operator| {
            if let Some(Throttle { bandwidth, burst }) = throttle {
                operator = operator.layer(ThrottleLayer::new(bandwidth, burst));
            }

            if let Some(limit) = &limit {
                operator = operator.layer(limit.clone());
            }

            Operator::new(operator.layer(LoggingLayer::default()))
        };
        let retry = RetryLayer::new()
            .with_max_times(max_retries)
            .with_jitter()
            .with_notify(CompactRetryInterceptor);

        let _guard = runtime().enter();
        Ok(Self {
            lister: blocking(operator.clone())?,
            operator: blocking(operator.layer(retry))?,
            max_retries,
        })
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
                if let Ok(e) = &entry
                    && e.path() == "/"
                {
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
    /// opendal would do that by itself, but 0.59.5 asks for ever for a folder
    /// that is "not found".
    ///
    /// An FTP server doesn't say what a link leads to. There one that has the
    /// name of a file or of a folder of packs is an error, and a warning names
    /// any other.
    fn files(&self, tpe: FileType) -> RusticResult<Vec<Entry>> {
        let failed = |err| {
            RusticError::with_source(ErrorKind::Backend, "Listing failed for `{type}`", err)
                .attach_context("type", tpe.to_string())
        };
        let options = ListOptions {
            recursive: self.operator.info().capability().list_with_recursive,
            ..Default::default()
        };
        let top = tpe.dirname().to_string() + "/";
        let mut folders = vec![top.clone()];
        let mut files = Vec::new();
        while let Some(folder) = folders.pop() {
            let mut begun = false;
            for entry in self.entries(&folder, &options).map_err(failed)? {
                // An error ends opendal's listing. So "not found" is the
                // folder, if it comes first; a file that goes meanwhile is
                // left out by opendal. A folder below was seen in the one
                // above it.
                let Some(entry) = listed(entry, tpe) else {
                    if begun || folder != top || !self.is_missing(&folder).map_err(failed)? {
                        return Err(RusticError::new(
                            ErrorKind::Backend,
                            "Listing `{type}` broke off: `{folder}` or the rest of it was not found.",
                        )
                        .attach_context("type", tpe.to_string())
                        .attach_context("folder", folder));
                    }
                    break;
                };
                let entry = entry?;
                begun = true;
                let path = path_in(&entry, &folder).unwrap_or_else(|| entry.path().to_string());
                // A folder's path ends with '/', but for a link to one, which
                // isn't followed. 0.59.5's ipmfs calls folders files.
                if path.ends_with('/') {
                    // Some services give the folder itself, too, and FTP
                    // servers `.` and `..`.
                    let itself = path == folder || matches!(entry.name(), "./" | "../");
                    if !options.recursive && !itself {
                        folders.push(path);
                    }
                } else if entry.metadata().is_file() {
                    files.push(entry);
                } else if self.is_ftp() {
                    // It is a link: `ls` lines of other kinds aren't understood.
                    if Id::parse_some(entry.name(), tpe).is_some()
                        || folder == "data/" && is_pack_folder(entry.name())
                    {
                        return Err(failed(ftp_link(&path)));
                    }
                    warn!(
                        "`{path}` is a link, which isn't followed over FTP: if it leads to a folder, what is in it isn't listed"
                    );
                }
            }
        }
        Ok(files)
    }

    /// What `folder` holds, up to its end or an error that isn't tried again.
    ///
    /// After an error that is, the listing starts again from the beginning.
    /// [`RetryLayer`] would go on with the broken one instead, and some of
    /// opendal 0.59.5's have lost their place by then: fs and Dropbox say that
    /// it is at its end, and where a link had to be looked up that entry is
    /// left out.
    ///
    /// A line of an FTP server that wasn't understood is an error, too. So is
    /// an entry of another folder, which opendal makes of a path that it can't
    /// read: 0.59.5's onedrive does if the server names the drive by its ID.
    /// And a folder that isn't given itself where it should be was "not found",
    /// as is one of which an FTP server only gives what `ls` says against it.
    ///
    /// A refusal is tried again, too, where opendal calls it an error for now, as
    /// 0.59.5's webdav does: ownCloud answers 403 while a file is locked. That
    /// goes for `/` as well (`is_missing`). If the server always refuses it, that
    /// costs 31 to 62 seconds each time with the default `retry`, but a refusal
    /// that passes must not make what `/` shows count as missing.
    fn entries(
        &self,
        folder: &str,
        options: &ListOptions,
    ) -> opendal::Result<Vec<opendal::Result<Entry>>> {
        let ftp = self.is_ftp();
        // The paths in the repository's own folder don't start with its "/".
        let walked = !options.recursive && folder != "/";
        let list = || {
            let mut entries = Vec::new();
            let mut said = None;
            for entry in self.lister.lister_options(folder, options.clone())? {
                match entry {
                    Err(err) if err.is_temporary() => return Err(err),
                    Ok(entry) if walked && path_in(&entry, folder).is_none() => {
                        entries.push(Err(opendal::Error::new(
                            opendal::ErrorKind::Unexpected,
                            format!("`{}` was listed in `{folder}`", entry.path()),
                        )));
                    }
                    Ok(entry) if ftp => match understood(entry, folder) {
                        Ok(entry) if is_message(&entry, folder) => {
                            let path = entry.path();
                            let line = path.strip_prefix(folder).unwrap_or(path);
                            said = said.or_else(|| Some(line.to_string()));
                        }
                        entry => entries.push(entry),
                    },
                    entry => entries.push(entry),
                }
            }
            if let Some(line) = said {
                // That the folder isn't there is one of the things `ls` says.
                let kind = if entries.is_empty() {
                    warn!("Listing `{folder}`, the FTP server said: {line}");
                    opendal::ErrorKind::NotFound
                } else {
                    opendal::ErrorKind::Unexpected
                };
                entries.push(Err(opendal::Error::new(
                    kind,
                    format!("listing `{folder}`, the FTP server said: {line}"),
                )));
            }
            if walked && entries.is_empty() && self.gives_folder_itself() {
                entries.push(Err(opendal::Error::new(
                    opendal::ErrorKind::NotFound,
                    format!("nothing was listed for `{folder}`, not even itself"),
                )));
            }
            Ok(entries)
        };
        let mut attempt = 0;
        list.retry(
            ExponentialBuilder::default()
                .with_jitter()
                .with_max_times(self.max_retries),
        )
        .when(opendal::Error::is_temporary)
        .notify(|err, duration| {
            attempt += 1;
            warn!(
                "Error {err} at {duration:?}, listing `{folder}` from the start again (attempt {attempt})"
            );
        })
        .call()
    }

    fn is_ftp(&self) -> bool {
        self.operator.info().scheme() == "ftp"
    }

    /// Whether a listing of a folder by this service has the folder itself in
    /// it, also if it is empty. These services give nothing at all, and no
    /// error, for one that is "not found". So do pcloud, yandex-disk and sftp,
    /// but the first two give nothing for an empty folder, too, and sftp gives
    /// the folder itself only if the server lists `.`.
    fn gives_folder_itself(&self) -> bool {
        matches!(
            self.operator.info().scheme(),
            "azdls" | "azfile" | "fs" | "ipmfs" | "onedrive" | "webdav" | "webhdfs"
        )
    }

    /// What is known of `config`, or `None` if it isn't there: `init` writes a
    /// new one then.
    ///
    /// An FTP server can show a folder that it can't read as an empty one, as
    /// vsftpd does, so there the file itself is asked for, too.
    fn config(&self) -> opendal::Result<Option<Metadata>> {
        match self.operator.stat("config") {
            Err(err) if err.kind() == opendal::ErrorKind::NotFound => {
                let mut missing = self.is_missing("config")?;
                if missing && self.is_ftp() {
                    missing = match self.operator.read("config") {
                        Err(err) if err.kind() == opendal::ErrorKind::NotFound => true,
                        read => read.map(|_| false)?,
                    };
                }
                if missing {
                    return Ok(None);
                }
                Err(opendal::Error::new(
                    opendal::ErrorKind::Unexpected,
                    "`config` was not found, but it may be there",
                )
                .set_source(err))
            }
            result => result.map(Some),
        }
    }

    /// Whether `path` in the repository's own folder, which was "not found",
    /// isn't there: that folder must not show it.
    ///
    /// An FTP server says "not found" (550) of a folder that it refuses, too,
    /// and can show such a folder as an empty one. So there the repository's
    /// folder has to be listed; elsewhere it may be missing or refused.
    ///
    /// fs isn't asked: what it shows but doesn't find is a link that leads
    /// nowhere, which opendal 0.59.5 leaves out of a listing. And a link beside
    /// the repository that can't be looked up would be an error.
    ///
    /// Other services can fail at what is beside the repository, too: 0.59.5's
    /// onedrive can't read a folder with a notebook in it. That must not stop
    /// `init`, so `config` is missing then, with a warning. A folder isn't, as
    /// `prune` would take what is in it for gone.
    fn is_missing(&self, path: &str) -> opendal::Result<bool> {
        if self.operator.exists(path)? {
            return Ok(false);
        }
        let ftp = self.is_ftp();
        if !ftp && (!self.gives_folder_itself() || self.operator.info().scheme() == "fs") {
            return Ok(true);
        }
        let above = self
            .entries(get_parent(path), &ListOptions::default())
            .unwrap_or_else(|err| vec![Err(err)]);
        if ftp && above.is_empty() && path != "config" {
            return Ok(false);
        }
        for entry in above {
            match entry {
                // The path can start with a part of the repository's own folder
                // (`path_in`).
                Ok(entry) if entry.name().trim_end_matches('/') == path.trim_end_matches('/') => {
                    return Ok(false);
                }
                Ok(_) => {}
                Err(err) if err.kind() == opendal::ErrorKind::NotFound => return Ok(!ftp),
                Err(err) if err.kind() == opendal::ErrorKind::PermissionDenied && !ftp => {
                    return Ok(true);
                }
                Err(err)
                    if err.kind() == opendal::ErrorKind::Unexpected
                        && !err.is_temporary()
                        && !ftp =>
                {
                    if path == "config" {
                        warn!(
                            "`config` was not found, and is taken for missing: the folder it would be in can't be listed: {err}"
                        );
                        return Ok(true);
                    }
                    return Err(opendal::Error::new(
                        opendal::ErrorKind::Unexpected,
                        format!(
                            "`{path}` was not found, but it may be there, as the folder above it can't be listed; if it isn't there, make it"
                        ),
                    )
                    .set_source(err));
                }
                Err(err) => return Err(err),
            }
        }
        Ok(true)
    }
}

/// BackOtter: whether `name` is that of a folder in `data/` that packs are in,
/// such as `ab`, or `AB` where the file system or the server ignores the case.
fn is_pack_folder(name: &str) -> bool {
    matches!(name.as_bytes(), [a, b]
        if a.is_ascii_hexdigit() && b.is_ascii_hexdigit())
}

/// BackOtter: the path of `entry` in the listing of `folder`, or `None` if it
/// is in another folder. Something can stand before `folder` in it, up to a `/`:
///
/// - `OneDrive` gives paths percent-encoded. 0.59.5's onedrive takes as many
///   bytes off them as the repository's own folder has without that, so of
///   `/my%20repo/keys/a` in `/my repo` it makes `o/keys/a`.
/// - A `WebDAV` server may give whole URLs, and 0.59.5's webdav then makes
///   `http://host/keys/a` of them.
fn path_in(entry: &Entry, folder: &str) -> Option<String> {
    let (path, name) = (entry.path(), entry.name());
    let is_folder = |path: &str| {
        path.strip_suffix(folder)
            .is_some_and(|before| before.is_empty() || before.ends_with('/'))
    };
    if path != folder && path.strip_suffix(name).is_some_and(is_folder) {
        return Some(format!("{folder}{name}"));
    }
    if is_folder(path) {
        return Some(folder.to_string());
    }
    path.starts_with(folder).then(|| path.to_string())
}

/// BackOtter: the error for a repository file or a folder of packs that is a
/// link on an FTP server, which doesn't say what the link leads to.
fn ftp_link(path: &str) -> opendal::Error {
    opendal::Error::new(
        opendal::ErrorKind::Unsupported,
        format!("`{path}` is a link, which isn't supported over FTP"),
    )
}

/// BackOtter: `entry` of `folder` on an FTP server, or an error if it is a
/// line that wasn't understood. suppaftp 10.0.2 makes such a line a file that
/// is called what the whole line says, for example where the group's name has
/// a space in it, or where a `+` (an ACL) or a `.` (`SELinux`) follows the mode.
///
/// Other lines, such as `total 8`, aren't entries. The folder itself and the
/// one above it, which some servers list too, aren't needed.
fn understood(entry: Entry, folder: &str) -> opendal::Result<Entry> {
    // A folder or a link was understood.
    if !entry.metadata().is_file() {
        return Ok(entry);
    }
    let path = entry.path();
    let line = path.strip_prefix(folder).unwrap_or(path);
    let starts_like = |form: &[&[u8]]| {
        line.len() > form.len()
            && line
                .bytes()
                .zip(form)
                .all(|(byte, any)| any.contains(&byte))
    };
    // GNU ls writes `?` for all that it can't look up but the name.
    let (mode, digit): (&[u8], &[u8]) = (b"-rwxsStT?", b"0123456789");
    let ls = [&[b"-dl?", mode, mode, mode][..], &[mode; 6]].concat();
    let dos = [digit, digit, b"-", digit, digit, b"-", digit, digit];
    // A name can start with a date, too, so a time has to follow it.
    let time = line.split_whitespace().nth(1).unwrap_or_default();
    let time = time.starts_with(|c: char| c.is_ascii_digit()) && time.contains(':');
    if (starts_like(&ls) || starts_like(&dos) && time)
        && !line.ends_with(" .")
        && !line.ends_with(" ..")
    {
        return Err(opendal::Error::new(
            opendal::ErrorKind::Unexpected,
            format!("the FTP server's line `{line}` was not understood"),
        ));
    }
    Ok(entry)
}

/// BackOtter: whether `entry` of `folder` on an FTP server is no file, but a
/// message such as `ls: data/ab/: Permission denied`: some servers run `ls` and
/// send what it says against a folder as if it were a line of the listing, with
/// success.
///
/// suppaftp gives a line that it can't read no size and no time. A header such
/// as `insgesamt 8` is such a line, too, but has no `: ` in it.
fn is_message(entry: &Entry, folder: &str) -> bool {
    let (path, metadata) = (entry.path(), entry.metadata());
    metadata.is_file()
        && metadata.content_length() == 0
        && metadata.last_modified().map(SystemTime::from) == Some(SystemTime::UNIX_EPOCH)
        && path.strip_prefix(folder).unwrap_or(path).contains(": ")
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
            let found = self.config().map(|config| config.is_some());
            return Ok(if config_exists(found)? {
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
            return match self.config() {
                Ok(Some(meta)) => Ok(vec![(Id::default(), length(&meta, "config", tpe).unwrap_or_default())]),
                Ok(None) => Ok(Vec::new()),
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
    use opendal::{
        Capability, MetadataBuilder,
        raw::{
            OpCopy, OpCreateDir, OpList, OpPresign, OpRead, OpRename, OpStat, OpWrite, RpCreateDir,
            RpPresign, RpRename, RpStat, Service, ServiceInfo, oio,
        },
    };
    use rstest::rstest;
    use rustic_core::{
        ConfigOptions, Credentials, KeyOptions, Repository, RepositoryBackends, RepositoryOptions,
    };
    use serde::Deserialize;
    use std::{
        error::Error,
        fs,
        io::{BufRead, BufReader, Read, Write},
        net::{TcpListener, TcpStream},
        path::PathBuf,
        sync::{
            Mutex,
            atomic::{AtomicBool, AtomicUsize, Ordering},
        },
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

    /// BackOtter (RUSTSEC-2026-0194, -0195): a server's XML can't keep the
    /// CPU busy (80,000 attributes on one tag took 12 s, four times as many
    /// 16 times as long) nor take memory without a limit (namespaces). Fixed
    /// in quick-xml 0.41.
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
        let many: Vec<_> = (0..320_000).map(|i| format!("a{i}='' ")).collect();
        assert_eq!(list(many.concat()).unwrap(), [id]);
        assert!(start.elapsed() < Duration::from_secs(20));

        let namespaces = |n| {
            let all: Vec<_> = (0..n).map(|i| format!("xmlns:n{i}='' ")).collect();
            all.concat()
        };
        assert_eq!(list(namespaces(100)).unwrap(), [id]);
        let err = list(namespaces(1000)).unwrap_err().to_string();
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
        answering(move |n, _| answers[n.min(answers.len() - 1)].clone())
    }

    /// BackOtter: a server on this machine that gives `answer` for the number
    /// of the connection and the first line of the request; and how many it
    /// gave.
    fn answering(
        answer: impl Fn(usize, &str) -> (u16, String) + Send + 'static,
    ) -> (String, Arc<AtomicUsize>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let given = Arc::new(AtomicUsize::new(0));
        let count = given.clone();
        _ = thread::spawn(move || {
            for stream in listener.incoming() {
                let mut stream = BufReader::new(stream.unwrap());
                let mut length = 0;
                let mut line = String::new();
                _ = stream.read_line(&mut line).unwrap();
                let request = std::mem::take(&mut line);
                while stream.read_line(&mut line).unwrap() > 2 {
                    if let Some(l) = line.to_lowercase().strip_prefix("content-length:") {
                        length = l.trim().parse().unwrap();
                    }
                    line.clear();
                }
                _ = std::io::copy(&mut (&mut stream).take(length), &mut std::io::sink());
                let n = count.fetch_add(1, Ordering::SeqCst);
                let (status, body) = answer(n, &request);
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

    /// A `WebDAV` answer for one entry, with `propstats` for what is known of it.
    fn webdav_entry(path: &str, propstats: &str) -> String {
        format!(
            "<?xml version=\"1.0\"?><D:multistatus xmlns:D=\"DAV:\"><D:response>\
             <D:href>/{path}</D:href>{propstats}</D:response></D:multistatus>"
        )
    }

    fn propstat(properties: &str, status: &str) -> String {
        format!(
            "<D:propstat><D:prop><D:getlastmodified>Mon, 28 Dec 2026 10:00:00 GMT\
             </D:getlastmodified>{properties}</D:prop>\
             <D:status>HTTP/1.1 {status}</D:status></D:propstat>"
        )
    }

    fn webdav(url: &str, retry: &str) -> OpenDALBackend {
        OpenDALBackend::new("webdav", options([("endpoint", url), ("retry", retry)])).unwrap()
    }

    /// BackOtter: a `WebDAV` answer that opendal can't read is an error; a
    /// folder that isn't there has no entries.
    #[test]
    fn a_webdav_listing_is_whole_or_an_error() {
        let id = Id::random();
        let path = format!("snapshots/{}", id.to_hex().as_str());
        let known = propstat(
            "<D:resourcetype/><D:getcontentlength>7</D:getcontentlength>",
            "200 OK",
        );
        let unknown = propstat("", "404 Not Found");
        let list = |answer| {
            let (url, _) = server(vec![answer]);
            let backend = webdav(&url, "off");
            (
                backend.list(FileType::Snapshot),
                backend.list_with_size(FileType::Snapshot),
            )
        };
        // Properties with different statuses (RFC 4918 9.1), too.
        for propstats in [known.clone(), known.clone() + &unknown] {
            let (listed, sized) = list((207, webdav_entry(&path, &propstats)));
            assert_eq!(listed.unwrap(), [id]);
            assert_eq!(sized.unwrap(), [(id, 7)]);
        }
        let whole = webdav_entry(&path, &known);
        let (listed, sized) = list((207, whole[..whole.len() - 20].to_string()));
        assert!(listed.is_err(), "got {listed:?}");
        assert!(sized.is_err(), "got {sized:?}");
        let (listed, sized) = list((404, String::new()));
        assert_eq!(listed.unwrap(), []);
        assert_eq!(sized.unwrap(), []);
    }

    /// BackOtter: a folder is listed after a first answer that is an error
    /// for now, and if `retry` allows no second one that is an error.
    /// opendal 0.59.5's own recursion left the folder out in the first case.
    #[test]
    fn a_folder_is_asked_for_again() {
        let id = Id::random();
        let busy = (503, String::new());
        let known = propstat(
            "<D:resourcetype/><D:getcontentlength>7</D:getcontentlength>",
            "200 OK",
        );
        let page = webdav_entry(&format!("snapshots/{}", id.to_hex().as_str()), &known);
        let (url, given) = server(vec![busy.clone(), (207, page)]);
        let listed = webdav(&url, "1").list(FileType::Snapshot);
        assert_eq!(listed.unwrap(), [id]);
        assert_eq!(given.load(Ordering::SeqCst), 2);

        // A folder below, and one that stays busy.
        let ab = webdav_entry(
            "data/ab/",
            &propstat("<D:resourcetype><D:collection/></D:resourcetype>", "200 OK"),
        );
        let hex = id.to_hex();
        let pack = webdav_entry(&format!("data/ab/{}", hex.as_str()), &known);
        let (url, _) = server(vec![(207, ab.clone()), busy.clone(), (207, pack)]);
        assert_eq!(webdav(&url, "1").list(FileType::Pack).unwrap(), [id]);
        let (url, _) = server(vec![(207, ab), busy]);
        let listed = webdav(&url, "1").list(FileType::Pack);
        assert!(listed.is_err(), "got {listed:?}");
    }

    type Answers = Vec<opendal::Result<oio::Entry>>;

    /// BackOtter: a service whose listing of a folder gives the answers of
    /// this function, one by one, and then its end; it has nothing else. And
    /// what the service is called.
    struct Lists(Box<dyn Fn(&str) -> Answers + Send + Sync>, &'static str);

    struct Listing(IntoIter<opendal::Result<oio::Entry>>);

    impl oio::List for Listing {
        async fn next(&mut self) -> opendal::Result<Option<oio::Entry>> {
            self.0.next().transpose()
        }
    }

    impl std::fmt::Debug for Lists {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("Lists")
        }
    }

    fn unsupported<T>() -> opendal::Result<T> {
        Err(opendal::Error::new(opendal::ErrorKind::Unsupported, "no"))
    }

    impl Service for Lists {
        type Reader = ();
        type Writer = ();
        type Lister = Listing;
        type Deleter = ();
        type Copier = ();
        type Composer = ();

        fn info(&self) -> ServiceInfo {
            ServiceInfo::with_scheme(self.1)
        }
        fn capability(&self) -> Capability {
            Capability {
                list: true,
                ..Default::default()
            }
        }
        fn list(
            &self,
            _: &OperationContext,
            path: &str,
            _: OpList,
        ) -> opendal::Result<Self::Lister> {
            Ok(Listing((self.0)(path).into_iter()))
        }
        async fn create_dir(
            &self,
            _: &OperationContext,
            _: &str,
            _: OpCreateDir,
        ) -> opendal::Result<RpCreateDir> {
            unsupported()
        }
        async fn stat(&self, _: &OperationContext, _: &str, _: OpStat) -> opendal::Result<RpStat> {
            Err(opendal::Error::new(opendal::ErrorKind::NotFound, "no"))
        }
        fn read(&self, _: &OperationContext, _: &str, _: OpRead) -> opendal::Result<()> {
            unsupported()
        }
        fn write(&self, _: &OperationContext, _: &str, _: OpWrite) -> opendal::Result<()> {
            unsupported()
        }
        fn delete(&self, _: &OperationContext) -> opendal::Result<()> {
            unsupported()
        }
        fn copy(&self, _: &OperationContext, _: &str, _: &str, _: OpCopy) -> opendal::Result<()> {
            unsupported()
        }
        async fn rename(
            &self,
            _: &OperationContext,
            _: &str,
            _: &str,
            _: OpRename,
        ) -> opendal::Result<RpRename> {
            unsupported()
        }
        async fn presign(
            &self,
            _: &OperationContext,
            _: &str,
            _: OpPresign,
        ) -> opendal::Result<RpPresign> {
            unsupported()
        }
    }

    fn lists(
        retries: usize,
        list: impl Fn(&str) -> Answers + Send + Sync + 'static,
    ) -> OpenDALBackend {
        lists_as("lists", retries, list)
    }

    fn lists_as(
        scheme: &'static str,
        retries: usize,
        list: impl Fn(&str) -> Answers + Send + Sync + 'static,
    ) -> OpenDALBackend {
        let service = Arc::new(Lists(Box::new(list), scheme));
        let operator = opendal::Operator::from_parts(OperationContext::new(), service);
        OpenDALBackend::with_layers(operator, retries, None, None).unwrap()
    }

    fn file(folder: &str, id: &Id) -> oio::Entry {
        let path = format!("{folder}{}", id.to_hex().as_str());
        oio::Entry::with(path, MetadataBuilder::file(7).build())
    }

    /// BackOtter: a listing that breaks off with an error for now is started
    /// again, and none of it is given if that never helps. fs gives nothing
    /// more after such an error of `readdir` (EIO, ESTALE), and what came
    /// before it was taken for all.
    #[test]
    fn a_broken_listing_starts_again() {
        let ids: [Id; 3] = std::array::from_fn(|_| Id::random());
        // The listings from `good` on are whole.
        let list = |retries, good| {
            let given = AtomicUsize::new(0);
            let backend = lists(retries, move |folder| {
                let mut answers: Answers = ids.iter().map(|id| Ok(file(folder, id))).collect();
                if given.fetch_add(1, Ordering::SeqCst) < good {
                    let broken = opendal::Error::new(opendal::ErrorKind::Unexpected, "EIO");
                    answers.truncate(1);
                    answers.push(Err(broken.set_temporary()));
                }
                answers
            });
            backend.list(FileType::Snapshot)
        };
        assert_eq!(list(0, 0).unwrap(), ids);
        assert_eq!(list(1, 1).unwrap(), ids);
        for (retries, good) in [(0, 1), (1, 2)] {
            let listed = list(retries, good);
            let err = listed.unwrap_err();
            assert!(err.to_string().contains("EIO"), "{err}");
        }
    }

    /// BackOtter: a folder is known by its path. opendal 0.59.5's ipmfs says
    /// "file" of it, and no pack was listed.
    #[test]
    fn a_folder_that_is_called_a_file_is_listed() {
        let id = Id::random();
        let backend = lists(0, move |folder| {
            let name = if folder == "data/" {
                "data/ab/"
            } else {
                folder
            };
            // As opendal without debug assertions makes it.
            let mut ab = file("", &id);
            _ = ab.set_path(name);
            let mut answers = vec![Ok(ab)];
            if folder == "data/ab/" {
                answers.push(Ok(file(folder, &id)));
            }
            answers
        });
        assert_eq!(backend.list(FileType::Pack).unwrap(), [id]);
        assert_eq!(backend.list_with_size(FileType::Pack).unwrap(), [(id, 7)]);
        assert_eq!(backend.list(FileType::Snapshot).unwrap(), []);
    }

    /// BackOtter: a folder of packs can have an upper-case name where the case
    /// is ignored. Its packs are listed, too.
    #[test]
    fn a_folder_of_packs_in_upper_case_is_listed() {
        let ids: [Id; 3] = std::array::from_fn(|_| Id::random());
        let folders = ["data/AB/", "data/cD/", "data/ef/"];
        let backend = lists(0, move |folder| {
            if folder == "data/" {
                return folders
                    .map(|path| {
                        let dir = MetadataBuilder::dir().build();
                        Ok(oio::Entry::with(path.to_string(), dir))
                    })
                    .into();
            }
            let n = folders.iter().position(|path| *path == folder);
            vec![Ok(file(folder, &ids[n.expect(folder)]))]
        });
        let mut listed = backend.list(FileType::Pack).unwrap();
        listed.sort_unstable();
        let mut all = ids;
        all.sort_unstable();
        assert_eq!(listed, all);
    }

    /// BackOtter: `.` and `..` aren't gone into, and what is neither a file
    /// nor a folder is left out, whatever its name.
    #[test]
    fn what_is_no_file_of_the_repository_is_left_out() {
        let ids: [Id; 2] = std::array::from_fn(|_| Id::random());
        let backend = lists(0, move |folder| {
            assert!(!folder.contains("/."), "{folder}");
            let around = ["./", "../"].map(|name| {
                let path = format!("{folder}{name}");
                Ok(oio::Entry::with(path, MetadataBuilder::dir().build()))
            });
            let mut answers = Vec::from(around);
            let link = format!("{folder}{}", ids[1].to_hex().as_str());
            let unknown = MetadataBuilder::unknown().build();
            answers.push(Ok(oio::Entry::with(link, unknown)));
            answers.push(Ok(file(folder, &ids[0])));
            answers
        });
        assert_eq!(backend.list(FileType::Pack).unwrap(), [ids[0]]);
    }

    /// BackOtter: sends every request to the server at this address.
    struct SendTo(ReqwestTransport, String);

    impl HttpTransport for SendTo {
        async fn fetch(&self, mut request: Request<Buffer>) -> opendal::Result<Response<HttpBody>> {
            let target = request.uri().path_and_query().unwrap().to_string();
            *request.uri_mut() = (self.1.clone() + &target).parse().unwrap();
            self.0.fetch(request).await
        }
    }

    /// BackOtter: a service without an option for its address, at `url`.
    fn sent_to(url: String, scheme: &str, retries: usize) -> OpenDALBackend {
        sent_to_root(url, scheme, retries, "/")
    }

    fn sent_to_root(url: String, scheme: &str, retries: usize, root: &str) -> OpenDALBackend {
        let client = reqwest_client(&BTreeMap::new()).unwrap();
        let send = SendTo(ReqwestTransport::new(client), url);
        let context = OperationContext::new().with_http_transport(HttpTransporter::new(send));
        let operator =
            opendal::Operator::via_iter(scheme, options([("access_token", "t"), ("root", root)]))
                .unwrap()
                .with_context(context);
        OpenDALBackend::with_layers(operator, retries, None, None).unwrap()
    }

    /// BackOtter: Dropbox, which lists recursively by itself, page by page.
    /// opendal 0.59.5 takes any error for the last page, so when it was asked
    /// again the listing was at its end.
    #[test]
    fn a_dropbox_page_that_fails_is_no_end() {
        let ids = [Id::random(), Id::random()];
        let page = |id: &Id, more| {
            let page = format!(
                r#"{{"entries":[{{".tag":"file","name":"{}","size":7,
                "client_modified":"2026-12-28T10:00:00Z"}}],"cursor":"c","has_more":{more}}}"#,
                id.to_hex().as_str()
            );
            (200, page)
        };
        let (first, second) = (page(&ids[0], true), page(&ids[1], false));
        let busy = (503, String::new());
        let list = |answers| {
            let (url, _) = server(answers);
            sent_to(url, "dropbox", 1).list(FileType::Snapshot)
        };
        assert_eq!(list(vec![first.clone(), second.clone()]).unwrap(), ids);
        let again = vec![busy.clone(), first.clone(), second.clone()];
        assert_eq!(list(again).unwrap(), ids);
        let again = vec![first.clone(), busy.clone(), first.clone(), second];
        assert_eq!(list(again).unwrap(), ids);
        for answers in [vec![busy.clone()], vec![first, busy]] {
            let listed = list(answers);
            assert!(listed.is_err(), "got {listed:?}");
        }
    }

    /// BackOtter: 429 (too many requests) is tried again as often as `retry`
    /// says, and no more, whether opendal does so for the service (azblob) or
    /// not (webdav).
    #[test]
    fn too_many_requests_is_tried_again() {
        let id = Id::random();
        let busy = (429, "busy".to_string());
        let contents = (200, "contents".to_string());
        for backend in [azblob, webdav] {
            let (url, given) = server(vec![busy.clone(), contents.clone()]);
            let read = backend(&url, "1").read_full(FileType::Snapshot, &id);
            assert_eq!(read.unwrap(), "contents");
            assert_eq!(given.load(Ordering::SeqCst), 2);
            for (retry, requests) in [("off", 1), ("2", 3)] {
                let (url, given) = server(vec![busy.clone()]);
                let read = backend(&url, retry).read_full(FileType::Snapshot, &id);
                assert!(read.unwrap_err().to_string().contains("busy"));
                assert_eq!(given.load(Ordering::SeqCst), requests);
            }
        }
        let page = (200, azblob_page(&id, ""));
        let (url, given) = server(vec![busy, page]);
        let listed = azblob(&url, "default").list(FileType::Snapshot);
        assert_eq!(listed.unwrap(), [id]);
        assert_eq!(given.load(Ordering::SeqCst), 2);
    }

    /// BackOtter: a folder that may not be read is an error: `prune` would
    /// take every pack for unused.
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

    /// BackOtter: a repository file that is a symlink is listed, with the size
    /// of what it leads to, and what is removed is the link.
    #[cfg(unix)]
    #[test]
    fn a_linked_file_is_listed() {
        use std::os::unix::fs::symlink;
        let dir = std::env::temp_dir().join(format!("rustic-opendal-links-{}", Id::random()));
        let options = options([("root", dir.to_str().unwrap()), ("retry", "off")]);
        let backend = OpenDALBackend::new("fs", options).unwrap();
        backend.create().unwrap();
        fs::create_dir(dir.join("away")).unwrap();
        for tpe in [
            FileType::Snapshot,
            FileType::Pack,
            FileType::Index,
            FileType::Key,
        ] {
            let (linked, chained, plain) = (Id::random(), Id::random(), Id::random());
            let path = |id| dir.join(backend.path(tpe, id));
            let away = dir.join("away").join(linked.to_hex().as_str());
            fs::write(&away, "contents").unwrap();
            symlink(&away, path(&linked)).unwrap();
            symlink(path(&linked), path(&chained)).unwrap();
            fs::write(path(&plain), "plain").unwrap();

            let mut listed = backend.list(tpe).unwrap();
            listed.sort_unstable();
            let mut all = vec![linked, chained, plain];
            all.sort_unstable();
            assert_eq!(listed, all, "{tpe}");
            let sized: BTreeMap<_, _> = backend.list_with_size(tpe).unwrap().into_iter().collect();
            let want = BTreeMap::from([(linked, 8), (chained, 8), (plain, 5)]);
            assert_eq!(sized, want, "{tpe}");
            assert_eq!(backend.read_full(tpe, &linked).unwrap(), "contents");

            // One that leads nowhere isn't listed (BACKOTTER.md, "Limits that
            // are upstream's too").
            let unused = Id::random();
            let nowhere = path(&unused);
            symlink(dir.join("nowhere"), &nowhere).unwrap();
            assert_eq!(backend.list(tpe).unwrap().len(), 3, "{tpe}");
            fs::remove_file(nowhere).unwrap();

            backend.remove(tpe, &chained, false).unwrap();
            backend.remove(tpe, &linked, false).unwrap();
            assert_eq!(backend.list(tpe).unwrap(), [plain], "{tpe}");
            assert!(fs::symlink_metadata(path(&linked)).is_err());
            assert_eq!(fs::read(&away).unwrap(), b"contents");
        }
        fs::remove_dir_all(&dir).unwrap();
    }

    /// BackOtter: a link in the repository's own folder that can't be looked up
    /// says nothing of what isn't there.
    #[cfg(unix)]
    #[test]
    fn a_link_beside_the_repository_is_no_error() {
        let dir = std::env::temp_dir().join(format!("rustic-opendal-beside-{}", Id::random()));
        fs::create_dir(&dir).unwrap();
        // It leads to itself: ELOOP.
        std::os::unix::fs::symlink(dir.join("loop"), dir.join("loop")).unwrap();
        let options = options([("root", dir.to_str().unwrap()), ("retry", "off")]);
        let backend = OpenDALBackend::new("fs", options).unwrap();
        let listed: Vec<_> = ALL_FILE_TYPES
            .into_iter()
            .map(|tpe| (tpe, backend.list(tpe)))
            .collect();
        fs::remove_dir_all(&dir).unwrap();
        for (tpe, listed) in listed {
            assert_eq!(listed.unwrap(), [], "{tpe}");
        }
    }

    /// BackOtter: a link that can't be looked up is an error, also where that
    /// is tried again: opendal then went on with the entry after it.
    #[cfg(unix)]
    #[test]
    fn a_link_that_cannot_be_looked_up_is_an_error() {
        let dir = std::env::temp_dir().join(format!("rustic-opendal-loop-{}", Id::random()));
        let options = options([("root", dir.to_str().unwrap()), ("retry", "1")]);
        let backend = OpenDALBackend::new("fs", options).unwrap();
        backend.create().unwrap();
        let path = dir.join(backend.path(FileType::Snapshot, &Id::random()));
        // It leads to itself: ELOOP.
        std::os::unix::fs::symlink(&path, &path).unwrap();
        let (listed, sized) = (
            backend.list(FileType::Snapshot),
            backend.list_with_size(FileType::Snapshot),
        );
        fs::remove_dir_all(&dir).unwrap();
        assert!(listed.is_err(), "got {listed:?}");
        assert!(sized.is_err(), "got {sized:?}");
    }

    /// BackOtter: what a folder of `ftp_server` holds that can't be opened, but
    /// is shown as an empty one, as vsftpd does.
    const REFUSED: &str = "refused";

    /// BackOtter: an FTP server on this machine whose folders and files hold
    /// the lines that `holds` gives, and which refuses (550) those it gives
    /// none for; and the commands it got.
    fn ftp_server(
        holds: impl Fn(&str) -> Option<String> + Clone + Send + 'static,
    ) -> (String, Arc<Mutex<Vec<String>>>) {
        fn serve(
            stream: TcpStream,
            holds: impl Fn(&str) -> Option<String>,
            commands: &Mutex<Vec<String>>,
        ) -> std::io::Result<()> {
            let mut stream = BufReader::new(stream);
            stream.get_mut().write_all(b"220 hello\r\n")?;
            let data = TcpListener::bind("127.0.0.1:0")?;
            let mut line = String::new();
            while stream.read_line(&mut line)? > 0 {
                let command = line.trim_end().to_string();
                line.clear();
                commands.lock().unwrap().push(command.clone());
                let (word, argument) = command.split_once(' ').unwrap_or((&command, ""));
                let answer = match word {
                    "USER" => "331 password".to_string(),
                    "PASS" => "230 in".to_string(),
                    "PASV" => {
                        let port = data.local_addr()?.port();
                        format!("227 ready (127,0,0,1,{},{})", port / 256, port % 256)
                    }
                    "LIST" | "RETR" => {
                        if let Some(mut lines) = holds(argument) {
                            if lines == REFUSED {
                                lines.clear();
                            }
                            stream.get_mut().write_all(b"150 here it is\r\n")?;
                            data.accept()?.0.write_all(lines.as_bytes())?;
                            "226 done".to_string()
                        } else {
                            // The client connects before it reads the answer.
                            _ = data.accept()?;
                            "550 no".to_string()
                        }
                    }
                    "CWD" if holds(argument).as_deref() == Some(REFUSED) => "550 no".to_string(),
                    "CWD" => "250 done".to_string(),
                    _ => "200 done".to_string(),
                };
                write!(stream.get_mut(), "{answer}\r\n")?;
            }
            Ok(())
        }
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("ftp://{}", listener.local_addr().unwrap());
        let commands = Arc::new(Mutex::new(Vec::new()));
        let got = commands.clone();
        _ = thread::spawn(move || {
            for stream in listener.incoming() {
                let (holds, got) = (holds.clone(), got.clone());
                _ = thread::spawn(move || serve(stream.unwrap(), holds, &got));
            }
        });
        (url, commands)
    }

    /// BackOtter: an FTP server says of a folder that it refuses what it says
    /// of one that isn't there (550). The folder above tells which it is.
    /// opendal 0.59.5's own recursion asked again and again, without an end.
    #[test]
    fn an_ftp_folder_that_is_refused_is_an_error() {
        let id = Id::random();
        let hex = id.to_hex().as_str().to_string();
        let backend = |list: &[(&'static str, String)]| {
            let list: BTreeMap<_, _> = list.iter().cloned().collect();
            let (url, _) = ftp_server(move |path| list.get(path.trim_matches('/')).cloned());
            OpenDALBackend::new("ftp", options([("endpoint", &url), ("retry", "off")])).unwrap()
        };
        let folder = |name| format!("drwxr-xr-x 2 me me 4096 Dec 28 2026 {name}\r\n");
        let pack = format!("-rw-r--r-- 1 me me 7 Dec 28 2026 {hex}\r\n");

        // `.` and `..` lead to no folder of the repository.
        let around = folder(".") + &folder("..");
        let whole = backend(&[
            ("data", format!("{around}{}", folder("ab"))),
            ("data/ab", around + &pack),
        ]);
        assert_eq!(whole.list_with_size(FileType::Pack).unwrap(), [(id, 7)]);
        let below = backend(&[("data", folder("ab"))]);
        assert!(below.list(FileType::Pack).is_err());
        let refused = backend(&[("", folder("snapshots"))]);
        assert!(refused.list(FileType::Snapshot).is_err());
        // Nor does the folder above tell, if that is refused, too.
        let all_refused = backend(&[]);
        assert!(all_refused.list(FileType::Snapshot).is_err());
        assert!(all_refused.list_with_size(FileType::Pack).is_err());
        let missing = backend(&[("", folder("data"))]);
        assert_eq!(missing.list(FileType::Snapshot).unwrap(), []);

        // An empty folder is none that is refused with success and no line.
        let two = folder("ab") + &folder("cd");
        let empty = |cd: &str| {
            backend(&[
                ("data", two.clone()),
                ("data/ab", pack.clone()),
                ("data/cd", cd.to_string()),
            ])
        };
        assert_eq!(empty("").list(FileType::Pack).unwrap(), [id]);
        assert_eq!(empty("total 0\r\n").list(FileType::Pack).unwrap(), [id]);

        // Nor is there a repository whose own folder is empty.
        let all_refused = backend(&[("", String::new())]);
        assert!(all_refused.list(FileType::Snapshot).is_err());

        // A link that would be listed is an error, any other one isn't.
        let link =
            |name: &str| format!("lrwxrwxrwx 1 me me 9 Dec 28 2026 {name} -> /away/{name}\r\n");
        let linked = backend(&[("snapshots", link(&hex)), ("index", link("latest"))]);
        let err = linked.list(FileType::Snapshot).unwrap_err().to_string();
        assert!(err.contains("is a link"), "{err}");
        assert!(linked.list_with_size(FileType::Snapshot).is_err());
        assert_eq!(linked.list(FileType::Index).unwrap(), []);

        // Nor if its line for the folder isn't understood.
        for line in [
            "drwxr-x--- 2 me domain users 4096 Dec 28 2026 snapshots",
            "drwxr-x---+ 2 me me 4096 Dec 28 2026 snapshots",
            "drwxr-x---. 2 me me 4096 Dec 28 2026 snapshots",
            "lrwxrwxrwx. 1 me me 9 Dec 28 2026 snapshots -> /elsewhere/snapshots",
            "12-28-2026  03:19PM  <DIR>  snapshots",
        ] {
            let lines = format!("{}{line}\r\n", folder("data"));
            let refused = backend(&[("", lines)]);
            let err = refused.list(FileType::Snapshot).unwrap_err().to_string();
            assert!(err.contains(line), "{line}: {err}");
        }
    }

    /// BackOtter: keeps the warnings of all tests.
    struct Warnings(Mutex<Vec<String>>);

    static WARNINGS: Warnings = Warnings(Mutex::new(Vec::new()));

    impl Warnings {
        /// Keeps them from here on.
        fn keep() {
            static KEPT: std::sync::Once = std::sync::Once::new();
            KEPT.call_once(|| {
                log::set_logger(&WARNINGS).expect("nothing else sets one");
                log::set_max_level(log::LevelFilter::Warn);
            });
        }

        /// How many have `text` in them.
        fn with(text: &str) -> usize {
            let kept = WARNINGS.0.lock().unwrap();
            kept.iter().filter(|line| line.contains(text)).count()
        }
    }

    impl log::Log for Warnings {
        fn enabled(&self, metadata: &log::Metadata<'_>) -> bool {
            metadata.level() == log::Level::Warn
        }
        fn log(&self, record: &log::Record<'_>) {
            if self.enabled(record.metadata()) {
                self.0.lock().unwrap().push(record.args().to_string());
            }
        }
        fn flush(&self) {}
    }

    /// BackOtter: an FTP server doesn't say what a link leads to, and opendal
    /// doesn't follow it. In the place of a folder of packs it is an error: its
    /// packs were left out without one. A warning names any other link that has
    /// no name of a repository file.
    #[test]
    fn a_link_over_ftp_is_an_error_or_a_warning() {
        Warnings::keep();
        let id = Id::random();
        let pack = format!(
            "-rw-r--r-- 1 me me 7 Dec 28 2026 {}\r\n",
            id.to_hex().as_str()
        );
        let backend = |link: &str| {
            let link = format!("lrwxrwxrwx 1 me me 5 Dec 28 2026 {link}\r\n");
            let folder = "drwxr-xr-x 2 me me 4096 Dec 28 2026 ab\r\n";
            let [data, files] = [folder, &pack].map(|line| format!("{link}{line}"));
            let (url, _) = ftp_server(move |path| match path.trim_matches('/') {
                "data" => Some(data.clone()),
                "data/ab" | "snapshots" => Some(files.clone()),
                _ => None,
            });
            OpenDALBackend::new("ftp", options([("endpoint", &url), ("retry", "off")])).unwrap()
        };
        for name in ["ef", "EF", "00"] {
            let linked = backend(&format!("{name} -> ../ef"));
            let err = linked.list(FileType::Pack).unwrap_err().to_string();
            assert!(err.contains(&format!("`data/{name}` is a link")), "{err}");
            assert!(linked.list_with_size(FileType::Pack).is_err(), "{name}");
            // Only in `data/` are folders of packs.
            assert_eq!(linked.list(FileType::Snapshot).unwrap(), [id], "{name}");
        }
        let linked = backend("old-disk -> /away");
        for (tpe, paths) in [
            (FileType::Pack, &["data/old-disk", "data/ab/old-disk"][..]),
            (FileType::Snapshot, &["snapshots/old-disk"]),
        ] {
            assert_eq!(linked.list(tpe).unwrap(), [id], "{tpe}");
            assert_eq!(linked.list_with_size(tpe).unwrap(), [(id, 7)], "{tpe}");
            for path in paths {
                // Two listings.
                assert_eq!(Warnings::with(&format!("`{path}` is a link,")), 2, "{path}");
            }
        }
    }

    /// BackOtter: some FTP servers run `ls`, and send what it says against a
    /// folder with success, as if it were a line. That is an error, unless the
    /// folder isn't there. Other lines that aren't entries are none.
    #[test]
    fn what_ls_says_over_ftp_is_no_file() {
        let id = Id::random();
        let folder = |name: &str| format!("drwxr-xr-x 2 me me 4096 Dec 28 2026 {name}\r\n");
        let pack = format!(
            "-rw-r--r-- 1 me me 7 Dec 28 2026 {}\r\n",
            id.to_hex().as_str()
        );
        let backend = |root: String, snapshots: &str, cd: &str| {
            let (snapshots, cd) = (format!("{snapshots}\r\n"), format!("{cd}\r\n"));
            let (data, pack) = (folder("ab") + &folder("cd"), pack.clone());
            let (url, _) = ftp_server(move |path| {
                let lines = match path.trim_matches('/') {
                    "" => &root,
                    "data" => &data,
                    "data/ab" => &pack,
                    "data/cd" => &cd,
                    "snapshots" => &snapshots,
                    _ => return None,
                };
                Some(lines.clone())
            });
            OpenDALBackend::new("ftp", options([("endpoint", &url), ("retry", "off")])).unwrap()
        };
        let root = folder("data") + &folder("snapshots");
        for said in [
            "ls: X: Permission denied",
            "/bin/ls: cannot open directory 'X': Permission denied",
            "ls: Öffnen des Verzeichnisses 'X' nicht möglich: Keine Berechtigung",
            "X: Permission denied",
        ] {
            let [top, below] = ["snapshots/", "data/cd/"].map(|folder| said.replace('X', folder));
            let refused = backend(root.clone(), &top, &below);
            for tpe in [FileType::Snapshot, FileType::Pack] {
                assert!(refused.list(tpe).is_err(), "{said}, {tpe}");
                assert!(refused.list_with_size(tpe).is_err(), "{said}, {tpe}");
            }
            // The repository's own folder, too.
            let refused = backend(said.replace('X', "."), &top, "");
            for tpe in [FileType::Snapshot, FileType::Config] {
                assert!(refused.list(tpe).is_err(), "{said}, {tpe}");
            }
            // Beside files that are listed.
            let part = backend(root.clone(), &format!("{pack}{top}"), "");
            let err = part.list(FileType::Snapshot).unwrap_err().to_string();
            assert!(err.contains(&top), "{err}");
        }
        // A folder that may be listed, but in which nothing can be looked up.
        for kind in ["-", "?"] {
            let line = format!(
                "{kind}????????? ? ? ? ?            ? {}",
                id.to_hex().as_str()
            );
            let closed = backend(root.clone(), &line, "");
            let err = closed.list(FileType::Snapshot).unwrap_err().to_string();
            assert!(err.contains(&line), "{err}");
        }

        // One that isn't there is no error.
        let missing = "ls: snapshots/: No such file or directory";
        let whole = backend(folder("data"), missing, "");
        assert_eq!(whole.list(FileType::Snapshot).unwrap(), []);
        assert_eq!(whole.list(FileType::Config).unwrap(), []);
        // Nor is a header in another language, or a file with such a name.
        for line in [
            "insgesamt 8",
            "итого 0",
            "total 4.0K",
            "-rw-r--r-- 1 me me 0 Dec 28 2026 ls: notes",
            "-rw-r--r-- 1 me me 7 Jan 1 1970 ls: notes",
        ] {
            let whole = backend(format!("{line}\r\n{root}"), line, line);
            assert_eq!(whole.list(FileType::Pack).unwrap(), [id], "{line}");
            assert_eq!(whole.list(FileType::Snapshot).unwrap(), [], "{line}");
            assert_eq!(whole.list(FileType::Config).unwrap(), [], "{line}");
        }
    }

    /// BackOtter: a service's answer to a listing of `folder`, which holds
    /// `names`, those of folders with a '/' at the end.
    type Listed = fn(folder: &str, names: &[String]) -> String;

    /// BackOtter: a folder that the one above it shows, but that is "not found"
    /// when it is listed, is an error, and an empty one isn't. opendal gives
    /// nothing at all for the first, and the folder itself for the second.
    #[test]
    #[allow(clippy::too_many_lines)]
    fn a_folder_that_is_shown_but_not_found_is_an_error() {
        const DATE: &str = "Mon, 28 Dec 2026 10:00:00 GMT";
        /// The folder or file that a request asks for.
        fn asked(request: &str) -> &'static str {
            let request = request.replace("%2F", "/");
            ["data/ab", "data/cd", "data", "snapshots", "config"]
                .into_iter()
                .find(|folder| {
                    request.contains(&format!("/{folder}"))
                        || request.contains(&format!("={folder}"))
                })
                .unwrap_or_default()
        }
        fn all(names: &[String], one: impl Fn(&str, bool) -> String, between: &str) -> String {
            let all: Vec<_> = names
                .iter()
                .map(|name| one(name.trim_end_matches('/'), name.ends_with('/')))
                .collect();
            all.join(between)
        }
        let webdav_list: Listed = |folder, names| {
            let of = |path: &str, dir| {
                let kind = if dir { "<D:collection/>" } else { "" };
                let known = format!(
                    "<D:resourcetype>{kind}</D:resourcetype><D:getcontentlength>7</D:getcontentlength>"
                );
                format!(
                    "<D:response><D:href>/{path}</D:href>{}</D:response>",
                    propstat(&known, "200 OK")
                )
            };
            let above = if folder.is_empty() {
                String::new()
            } else {
                format!("{folder}/")
            };
            format!(
                "<D:multistatus xmlns:D=\"DAV:\">{}{}</D:multistatus>",
                of(&above, true),
                all(names, |name, dir| of(&format!("{above}{name}"), dir), "")
            )
        };
        let ipmfs_list: Listed = |_, names| {
            let of = |name: &str, dir| {
                format!(r#"{{"Name":"{name}","Type":{},"Size":7}}"#, u8::from(dir))
            };
            // As kubo writes an empty folder.
            if names.is_empty() {
                return r#"{"Entries":null}"#.to_string();
            }
            format!(r#"{{"Entries":[{}]}}"#, all(names, of, ","))
        };
        let azdls_list: Listed = |folder, names| {
            let of = |name: &str, dir| {
                let path = format!("{folder}/{name}");
                format!(
                    r#"{{"name":"{}","isDirectory":"{dir}","contentLength":"7","etag":"0x1","lastModified":"{DATE}"}}"#,
                    path.trim_start_matches('/')
                )
            };
            format!(r#"{{"paths":[{}]}}"#, all(names, of, ","))
        };
        let azfile_list: Listed = |_, names| {
            let of = |name: &str, dir| {
                let kind = if dir { "Directory" } else { "File" };
                format!(
                    "<{kind}><Name>{name}</Name><FileId>1</FileId><Properties>\
                     <Content-Length>7</Content-Length><CreationTime/><LastAccessTime/>\
                     <LastWriteTime/><ChangeTime/><Last-Modified>{DATE}</Last-Modified>\
                     <Etag>1</Etag></Properties></{kind}>"
                )
            };
            format!(
                "<EnumerationResults><Entries>{}</Entries><NextMarker/></EnumerationResults>",
                all(names, of, "")
            )
        };
        let webhdfs_list: Listed = |_, names| {
            let of = |name: &str, dir| {
                let kind = if dir { "DIRECTORY" } else { "FILE" };
                format!(
                    r#"{{"pathSuffix":"{name}","type":"{kind}","length":7,"modificationTime":0}}"#
                )
            };
            format!(
                r#"{{"DirectoryListing":{{"partialListing":{{"FileStatuses":{{"FileStatus":[{}]}}}},"remainingEntries":0}}}}"#,
                all(names, of, ",")
            )
        };
        let webhdfs_list_all: Listed = |_, names| {
            let of = |name: &str, dir| {
                let kind = if dir { "DIRECTORY" } else { "FILE" };
                format!(
                    r#"{{"pathSuffix":"{name}","type":"{kind}","length":7,"modificationTime":0}}"#
                )
            };
            format!(
                r#"{{"FileStatuses":{{"FileStatus":[{}]}}}}"#,
                all(names, of, ",")
            )
        };
        let onedrive_list: Listed = |folder, names| onedrive_items("/drive/root:", folder, names);

        let azure = [
            ("filesystem", "f"),
            ("share_name", "f"),
            ("account_name", "a"),
            ("account_key", "a2V5"),
        ];
        for (scheme, more, list) in [
            ("webdav", &[][..], webdav_list),
            ("ipmfs", &[], ipmfs_list),
            ("azdls", &azure, azdls_list),
            ("azfile", &azure[1..], azfile_list),
            ("webhdfs", &[], webhdfs_list),
            (
                "webhdfs",
                &[("disable_list_batch", "true")],
                webhdfs_list_all,
            ),
            ("onedrive", &[], onedrive_list),
        ] {
            // opendal panics at each folder there where debug assertions are on.
            if scheme == "ipmfs" && cfg!(debug_assertions) {
                continue;
            }
            let id = Id::random();
            let pack = id.to_hex().as_str().to_string();
            // The repository's folder holds `shown`; asked for `refused`, the
            // server says `status`.
            let backend = |shown: &[&str], refused: &'static str, status: u16| {
                let shown: Vec<_> = shown.iter().map(ToString::to_string).collect();
                let pack = pack.clone();
                let (url, _) = answering(move |_, request| {
                    let folder = asked(request);
                    let names = match folder {
                        "" => shown.clone(),
                        "data" => vec!["ab/".to_string(), "cd/".to_string()],
                        "data/ab" => vec![pack.clone()],
                        "data/cd" => Vec::new(),
                        _ => return not_found(request),
                    };
                    if folder == refused {
                        return if status == 404 {
                            not_found(request)
                        } else {
                            (status, String::new())
                        };
                    }
                    // WebHDFS asks what the repository's folder is, too, and
                    // OneDrive what each folder is.
                    let body = if request.contains("GETFILESTATUS") {
                        r#"{"FileStatus":{"pathSuffix":"","type":"DIRECTORY","length":0,"modificationTime":0}}"#.to_string()
                    } else if request.contains("/root") && !request.contains("/children") {
                        onedrive_item("/drive/root:", "x", true)
                    } else {
                        list(folder, &names)
                    };
                    (
                        if request.starts_with("PROPFIND") {
                            207
                        } else {
                            200
                        },
                        body,
                    )
                });
                if scheme == "onedrive" {
                    return sent_to(url, scheme, 0);
                }
                let mut options = options([("endpoint", &url), ("retry", "off")]);
                options.extend(more.iter().map(|(k, v)| (k.to_string(), v.to_string())));
                OpenDALBackend::new(scheme, options).unwrap()
            };
            let whole = backend(&["data/"], "none", 404);
            assert_eq!(
                whole.list_with_size(FileType::Pack).unwrap(),
                [(id, 7)],
                "{scheme}"
            );
            assert_eq!(whole.list(FileType::Snapshot).unwrap(), [], "{scheme}");
            assert_eq!(whole.list(FileType::Config).unwrap(), [], "{scheme}");
            for gone in ["data/ab", "data/cd"] {
                let listed = backend(&["data/"], gone, 404).list(FileType::Pack);
                assert!(listed.is_err(), "{scheme}, {gone}: {listed:?}");
            }
            // The repository's own folder shows what is "not found".
            let shown = backend(&["data/", "snapshots/", "config"], "none", 404);
            for tpe in [FileType::Snapshot, FileType::Config] {
                let listed = shown.list(tpe);
                assert!(listed.is_err(), "{scheme}, {tpe}: {listed:?}");
            }
            // If it isn't there or is refused, nothing shows that.
            for status in [404, 403] {
                // Neither knows a refusal here: ipmfs has no status for it, and
                // webhdfs asks for that folder before all else.
                if status == 403 && ["ipmfs", "webhdfs"].contains(&scheme) {
                    continue;
                }
                let above = backend(&[], "", status);
                let listed = above.list(FileType::Snapshot);
                assert_eq!(listed.unwrap(), [], "{scheme}, {status}");
            }
        }
    }

    /// BackOtter: the same for fs and ipmfs, by what opendal makes of their
    /// answers: fs has no server, and ipmfs panics where debug assertions are on.
    #[test]
    fn a_folder_that_gives_nothing_is_an_error() {
        for scheme in ["fs", "ipmfs"] {
            let list = |gone: bool| {
                let backend = lists_as(scheme, 0, move |folder| {
                    let dir =
                        |path: &str| Ok(oio::Entry::new(path, MetadataBuilder::dir().build()));
                    match folder {
                        "data/" => vec![dir(folder), dir("data/ab/")],
                        "data/ab/" if gone => vec![],
                        _ => vec![dir(folder)],
                    }
                });
                backend.list(FileType::Pack)
            };
            assert_eq!(list(false).unwrap(), [], "{scheme}");
            let listed = list(true);
            assert!(listed.is_err(), "{scheme}: {listed:?}");
        }
    }

    /// BackOtter: something beside the repository that opendal can't read, such
    /// as a notebook on `OneDrive`, doesn't stop `init`. But a folder of the
    /// repository that is "not found" is an error then.
    #[test]
    fn what_is_beside_the_repository_does_not_stop_init() {
        Warnings::keep();
        let notebook = onedrive_item("/drive/root:", "notes", true).replace("folder", "package");
        let (url, _) = answering(move |_, request| {
            if request.contains("/root/children") {
                (200, format!(r#"{{"value":[{notebook}]}}"#))
            } else {
                (404, String::new())
            }
        });
        let backend = sent_to(url, "onedrive", 0);
        assert_eq!(backend.list(FileType::Config).unwrap(), []);
        assert_eq!(backend.list_with_size(FileType::Config).unwrap(), []);
        assert_eq!(Warnings::with("is taken for missing"), 2);
        let err = backend.list(FileType::Snapshot).unwrap_err().to_string();
        assert!(err.contains("`snapshots/` was not found, but"), "{err}");

        // An error for now says nothing, so it isn't "missing".
        let (url, _) = answering(|_, request| {
            let above = request.starts_with("PROPFIND / ");
            (if above { 503 } else { 404 }, String::new())
        });
        let listed = webdav(&url, "off").list(FileType::Config);
        assert!(listed.is_err(), "got {listed:?}");
    }

    /// BackOtter: a refusal of the repository's own folder can pass over
    /// `WebDAV`, as ownCloud answers 403 while a file is locked. So it is asked
    /// for again, and what it shows then, but is "not found", is an error.
    #[test]
    fn a_folder_above_that_is_refused_once_is_asked_for_again() {
        let list = |tpe: FileType| {
            let refused = AtomicBool::new(false);
            let (url, _) = answering(move |_, request| {
                if !request.starts_with("PROPFIND / ") {
                    return (404, String::new());
                }
                if !refused.swap(true, Ordering::SeqCst) {
                    return (403, String::new());
                }
                let shown = ["snapshots/", "data/", "config"].map(|path| {
                    let kind = if path.ends_with('/') { "<D:collection/>" } else { "" };
                    let known = format!(
                        "<D:resourcetype>{kind}</D:resourcetype><D:getcontentlength>7</D:getcontentlength>"
                    );
                    format!(
                        "<D:response><D:href>/{path}</D:href>{}</D:response>",
                        propstat(&known, "200 OK")
                    )
                });
                let shown = shown.concat();
                (
                    207,
                    format!("<D:multistatus xmlns:D=\"DAV:\">{shown}</D:multistatus>"),
                )
            });
            webdav(&url, "1").list(tpe)
        };
        // Each waits a second or two before it asks again, so all at once.
        thread::scope(|scope| {
            let lists = [FileType::Snapshot, FileType::Pack, FileType::Config]
                .map(|tpe| (tpe, scope.spawn(move || list(tpe))));
            for (tpe, listed) in lists {
                let listed = listed.join().unwrap();
                assert!(listed.is_err(), "{tpe}: {listed:?}");
            }
        });
    }

    /// BackOtter: a folder that is gone when it is listed is an error, also if
    /// the one above it doesn't show it any more: it can't be told from one that
    /// the server hides.
    #[test]
    fn a_folder_that_goes_meanwhile_is_an_error() {
        let known = propstat("<D:resourcetype><D:collection/></D:resourcetype>", "200 OK");
        let (url, _) = answering(move |n, request| match n {
            0 => (207, webdav_entry("data/ab/", &known)),
            _ if request.contains("/data/ab") => (404, String::new()),
            _ => (207, webdav_entry("data/", &known)),
        });
        let listed = webdav(&url, "off").list(FileType::Pack);
        assert!(listed.is_err(), "got {listed:?}");
    }

    /// BackOtter: pcloud and yandex-disk don't give a folder itself, so an empty
    /// one is no error there. Nor is one that is "not found" (BACKOTTER.md,
    /// "Upstream fixes taken on 0.14.0").
    #[test]
    fn a_folder_that_is_not_given_itself_can_be_empty() {
        let id = Id::random();
        let hex = id.to_hex().as_str().to_string();
        for scheme in ["pcloud", "yandex-disk"] {
            let pack = hex.clone();
            let (url, _) = answering(move |_, request| {
                let items = if request.contains("data/ab") {
                    vec![(format!("data/ab/{pack}"), false)]
                } else if request.contains("data/cd") {
                    vec![]
                } else {
                    ["data/ab", "data/cd"]
                        .map(|path| (path.to_string(), true))
                        .into()
                };
                let items: Vec<_> = items
                    .iter()
                    .map(|(path, dir)| {
                        if scheme == "pcloud" {
                            return format!(
                                r#"{{"path":"/{path}","isfolder":{dir},"size":7,
                                "modified":"Mon, 28 Dec 2026 10:00:00 +0000"}}"#
                            );
                        }
                        let kind = if *dir { "dir" } else { "file" };
                        format!(
                            r#"{{"path":"disk:/{path}","type":"{kind}","size":7,
                            "modified":"2026-12-28T10:00:00Z"}}"#
                        )
                    })
                    .collect();
                let (total, items) = (items.len(), items.join(","));
                let answer = if scheme == "pcloud" {
                    format!(
                        r#"{{"result":0,"metadata":{{"path":"/","modified":"","isfolder":true,
                        "contents":[{items}]}}}}"#
                    )
                } else {
                    format!(
                        r#"{{"type":"dir","path":"disk:/","modified":"",
                        "_embedded":{{"total":{total},"items":[{items}]}}}}"#
                    )
                };
                (200, answer)
            });
            let backend = if scheme == "pcloud" {
                let options = [
                    ("endpoint", url.as_str()),
                    ("username", "u"),
                    ("password", "p"),
                ];
                OpenDALBackend::new(scheme, options.map(|(k, v)| (k.into(), v.into())).into())
                    .unwrap()
            } else {
                sent_to(url, scheme, 0)
            };
            assert_eq!(backend.list(FileType::Pack).unwrap(), [id], "{scheme}");
        }
        // Nor does sftp, if the server doesn't list `.`.
        let empty = lists_as("sftp", 0, |folder| {
            let ab = oio::Entry::new("data/ab/", MetadataBuilder::dir().build());
            if folder == "data/" {
                vec![Ok(ab)]
            } else {
                vec![]
            }
        });
        assert_eq!(empty.list(FileType::Pack).unwrap(), []);
    }

    fn not_found(request: &str) -> (u16, String) {
        if request.contains("/api/v0/") {
            let error = r#"{"Message":"file does not exist","Code":0,"Type":"error"}"#;
            return (500, error.to_string());
        }
        (404, String::new())
    }

    /// An item in a `OneDrive` folder, whose path starts with `drive`.
    fn onedrive_item(parent: &str, name: &str, dir: bool) -> String {
        let kind = if dir {
            r#""folder":{"childCount":1}"#
        } else {
            r#""file":{"mimeType":""}"#
        };
        format!(
            r#"{{"id":"1","name":"{name}","lastModifiedDateTime":"2026-12-28T10:00:00Z",
            "eTag":"e","size":7,"parentReference":{{"path":"{parent}","driveId":"d","id":"2"}},{kind}}}"#
        )
    }

    /// A `OneDrive` listing of `folder`, on a drive whose paths start with `drive`.
    fn onedrive_items(drive: &str, folder: &str, names: &[String]) -> String {
        let parent = if folder.is_empty() {
            drive.to_string()
        } else {
            format!("{drive}/{folder}")
        };
        let items: Vec<_> = names
            .iter()
            .map(|name| onedrive_item(&parent, name.trim_end_matches('/'), name.ends_with('/')))
            .collect();
        format!(r#"{{"value":[{}]}}"#, items.join(","))
    }

    /// BackOtter: an entry of another folder than the one that is listed is an
    /// error. opendal's onedrive makes `ab/` of `data/ab/` if the server names
    /// the drive by its ID.
    #[test]
    fn an_entry_of_another_folder_is_an_error() {
        let id = Id::random();
        let list = |drive: &'static str, root: &str, tpe| {
            let hex = id.to_hex().as_str().to_string();
            let (url, _) = answering(move |_, request| {
                let Some(folder) = ["data/ab", "data", "snapshots"]
                    .into_iter()
                    .find(|folder| request.contains(folder))
                else {
                    return (404, String::new());
                };
                let name = if folder == "data" { "ab/" } else { &hex };
                let answer = if request.contains("/children") {
                    onedrive_items(drive, folder, &[name.to_string()])
                } else {
                    onedrive_item(drive, "x", true)
                };
                (200, answer)
            });
            sent_to_root(url, "onedrive", 0, root).list(tpe)
        };
        for tpe in [FileType::Pack, FileType::Snapshot] {
            assert_eq!(list("/drive/root:", "/", tpe).unwrap(), [id]);
            let err = list("/drives/d/root:", "/", tpe).unwrap_err().to_string();
            assert!(err.contains("was listed in"), "{err}");
            // opendal panics at these where debug assertions are on.
            if !cfg!(debug_assertions) {
                let listed = list("/drive/root:/my%20repo", "/my repo", tpe);
                assert_eq!(listed.unwrap(), [id]);
                let listed = list("/drive/root:/a/%C3%A9%20%E6%97%A5", "/a/é 日", tpe);
                assert_eq!(listed.unwrap(), [id]);
            }
        }
    }

    /// BackOtter: some `WebDAV` servers give whole URLs, and opendal leaves the
    /// host's name in the paths then. The files are listed all the same, and
    /// packs, too: those weren't, without an error.
    #[test]
    fn a_webdav_listing_with_whole_urls_is_listed() {
        let id = Id::random();
        let hex = id.to_hex().as_str().to_string();
        let backend = |gone: &'static str| {
            let hex = hex.clone();
            let (url, _) = answering(move |_, request| {
                let path = request.split(' ').nth(1).unwrap().trim_matches('/');
                let below = match path {
                    _ if path == gone => return (404, String::new()),
                    "" => vec!["data/".to_string(), "keys/".to_string()],
                    "data" => vec!["data/ab/".to_string(), "data/cd/".to_string()],
                    "data/ab" | "keys" => vec![format!("{path}/{hex}")],
                    "data/cd" => vec![],
                    _ => return (404, String::new()),
                };
                let of = |path: &str| {
                    let kind = if path.is_empty() || path.ends_with('/') {
                        "<D:resourcetype><D:collection/></D:resourcetype>"
                    } else {
                        "<D:getcontentlength>7</D:getcontentlength>"
                    };
                    format!(
                        "<D:response><D:href>http://host/{path}</D:href>{}</D:response>",
                        propstat(kind, "200 OK")
                    )
                };
                let itself = if path.is_empty() {
                    String::new()
                } else {
                    format!("{path}/")
                };
                let all: String = below.iter().map(|path| of(path)).collect();
                let all = of(&itself) + &all;
                (
                    207,
                    format!("<D:multistatus xmlns:D=\"DAV:\">{all}</D:multistatus>"),
                )
            });
            webdav(&url, "off")
        };
        let whole = backend("none");
        for tpe in [FileType::Pack, FileType::Key] {
            assert_eq!(whole.list(tpe).unwrap(), [id], "{tpe}");
            assert_eq!(whole.list_with_size(tpe).unwrap(), [(id, 7)], "{tpe}");
        }
        assert_eq!(whole.list(FileType::Snapshot).unwrap(), []);
        assert!(backend("data/ab").list(FileType::Pack).is_err());
        assert!(backend("keys").list(FileType::Key).is_err());
    }

    /// BackOtter: `OneDrive` gives paths percent-encoded, and opendal then
    /// leaves a part of the repository's own folder in them. The files are
    /// listed all the same, and what is "not found" but shown is an error.
    #[test]
    fn a_path_with_a_part_of_the_root_is_listed() {
        let id = Id::random();
        // `/my%20repo/`, `/a/%C3%A9%20%E6%97%A5/`, and one that ends like a
        // folder in it.
        for rest in ["o/", "20%E6%97%A5/", "data/", "x/data/ab/", ""] {
            let backend = |shown: &'static str| {
                lists_as("onedrive", 0, move |folder| {
                    let dir =
                        |path: String| Ok(oio::Entry::with(path, MetadataBuilder::dir().build()));
                    let itself = dir(folder.to_string());
                    match folder {
                        "/" => vec![itself, dir(format!("{rest}{shown}/"))],
                        "data/" => vec![itself, dir(format!("{rest}data/ab/"))],
                        "data/ab/" | "keys/" => {
                            vec![itself, Ok(file(&format!("{rest}{folder}"), &id))]
                        }
                        // As opendal does for one that is "not found".
                        _ => vec![],
                    }
                })
            };
            let whole = backend("data");
            for tpe in [FileType::Pack, FileType::Key] {
                assert_eq!(whole.list(tpe).unwrap(), [id], "{rest}, {tpe}");
                assert_eq!(whole.list_with_size(tpe).unwrap(), [(id, 7)]);
            }
            assert_eq!(whole.list(FileType::Snapshot).unwrap(), [], "{rest}");
            let hidden = backend("snapshots").list(FileType::Snapshot);
            assert!(hidden.is_err(), "{rest}: {hidden:?}");
        }
        // Only a whole name is one of the folder that was listed.
        let other = lists(0, move |folder| vec![Ok(file(&format!("my{folder}"), &id))]);
        assert!(other.list(FileType::Snapshot).is_err());
    }

    /// BackOtter: a config that may be there on an FTP server is an error, and
    /// `init` then writes nothing. It took it for missing, and wrote a new one.
    #[test]
    fn an_ftp_config_that_may_be_there_is_an_error() {
        let init = |lines: Option<&str>, config: Option<&str>| {
            let [lines, config] = [lines, config].map(|holds| holds.map(ToString::to_string));
            let (url, commands) = ftp_server(move |path| {
                let holds = if path == "config" { &config } else { &lines };
                holds.clone()
            });
            let options = options([("endpoint", &url), ("retry", "off")]);
            let backend = OpenDALBackend::new("ftp", options).unwrap();
            let listed = backend.list(FileType::Config);
            let sized = backend.list_with_size(FileType::Config);
            let made = Repository::new(
                &RepositoryOptions::default().no_cache(true),
                &RepositoryBackends::new(Arc::new(backend), None),
            )
            .unwrap()
            .init(
                &Credentials::password("x"),
                &KeyOptions::default(),
                &ConfigOptions::default(),
            );
            assert!(made.is_err());
            let wrote = commands
                .lock()
                .unwrap()
                .iter()
                .any(|c| c.starts_with("MKD") || c.starts_with("STOR"));
            (listed, sized, wrote)
        };
        for (lines, config) in [
            (Some("-rw-r--r--. 1 me me 7 Dec 28 2026 config\r\n"), None),
            (
                Some("-rw-r--r-- 1 me domain users 7 Dec 28 2026 config\r\n"),
                None,
            ),
            (Some("12-28-2026  03:19PM  7 config\r\n"), None),
            (None, None),
            // The folder can't be read, and vsftpd shows it as an empty one.
            (Some(""), Some("{}")),
        ] {
            let (listed, sized, wrote) = init(lines, config);
            assert!(listed.is_err(), "{lines:?}: {listed:?}");
            assert!(sized.is_err(), "{lines:?}: {sized:?}");
            assert!(!wrote, "{lines:?}");
        }
        // A link is one, too; the server follows it when it is read.
        for (line, size) in [
            ("-rw-r--r-- 1 me me 7 Dec 28 2026 config\r\n", 7),
            (
                "lrwxrwxrwx 1 me me 9 Dec 28 2026 config -> /away/config\r\n",
                0,
            ),
        ] {
            let (listed, sized, wrote) = init(Some(line), None);
            assert_eq!(listed.unwrap(), [Id::default()]);
            assert_eq!(sized.unwrap(), [(Id::default(), size)]);
            assert!(!wrote, "{line}");
        }
        // Without one `init` begins to write; this server takes nothing.
        for lines in ["", "total 0\r\n"] {
            let (listed, sized, wrote) = init(Some(lines), None);
            assert_eq!(listed.unwrap(), []);
            assert_eq!(sized.unwrap(), []);
            assert!(wrote);
        }
    }

    /// BackOtter: a line of an FTP server that isn't understood is an error,
    /// not a file that isn't listed; what isn't an entry is no error.
    #[test]
    fn an_ftp_line_that_is_not_understood_is_an_error() {
        let (first, second) = (Id::random(), Id::random());
        let line = |rest: &str, id: &Id| {
            format!("-rw-r--r--{rest} 7 Dec 28 2026 {}", id.to_hex().as_str())
        };
        let backend = |lines: String| {
            let (url, _) = ftp_server(move |_| Some(lines.clone()));
            OpenDALBackend::new("ftp", options([("endpoint", &url), ("retry", "off")])).unwrap()
        };
        let whole = backend(format!(
            "total 8\r\ndrwxr-xr-x+ 2 me me 4096 Dec 28 2026 .\r\n\
             drwxr-xr-x 2 me domain users 4096 Dec 28 2026 ..\r\n{}\r\n",
            line(" 1 me me", &first)
        ));
        assert_eq!(whole.list(FileType::Snapshot).unwrap(), [first]);
        assert_eq!(
            whole.list_with_size(FileType::Snapshot).unwrap(),
            [(first, 7)]
        );
        // Lines that are understood, of names that start with a date.
        let whole = backend(format!(
            "drwxr-xr-x 2 me me 4096 Dec 28 2026 12-28-2026\r\n\
             drwxr-xr-x 2 me me 4096 Dec 28 2026 12-28-26 10:30\r\n\
             -rw-r--r-- 1 me me 7 Dec 28 2026 12-28-2026\r\n\
             -rw-r--r-- 1 me me 7 Dec 28 2026 01-02-26 notes.txt\r\n{}\r\n",
            line(" 1 me me", &first)
        ));
        assert!(whole.is_missing("snapshots/").unwrap());
        for rest in [" 1 me domain users", "+ 1 me me", ". 1 me me"] {
            let (good, bad) = (line(" 1 me me", &first), line(rest, &second));
            let short = backend(format!("{good}\r\n{bad}\r\n"));
            for err in [
                short.list(FileType::Snapshot).map(|_| ()).unwrap_err(),
                short
                    .list_with_size(FileType::Snapshot)
                    .map(|_| ())
                    .unwrap_err(),
            ] {
                let err = err.to_string();
                assert!(err.contains(&bad), "{bad}: {err}");
            }
        }
    }

    /// BackOtter (RUSTSEC-2026-0271): no option starts an FTP command of its
    /// own, nor does the name of a file that a backup reads over FTP. suppaftp
    /// refuses them since 10.0.2; opendal 0.57 had 8, which didn't.
    #[test]
    fn a_line_break_starts_no_ftp_command() {
        let read = |option: &str, value: &str, name: &str| {
            let (url, commands) = ftp_server(|_| None);
            let mut options = options([("endpoint", &url), ("user", "me"), ("retry", "off")]);
            _ = options.insert(option.to_string(), value.to_string());
            let backend = Arc::new(OpenDALBackend::new("ftp", options).unwrap());
            let err = OpenFile(backend, name.to_string())
                .open()
                .map_err(|err| err.to_string())
                .and_then(|mut file| {
                    let read = file.read_to_end(&mut Vec::new());
                    read.map_err(|err| err.to_string())
                })
                .unwrap_err();
            let commands = commands.lock().unwrap().clone();
            assert!(!commands.iter().any(|c| c.contains("DELE")), "{commands:?}");
            assert!(!err.contains("secret"), "{err}");
            (err, commands)
        };
        for end in ["\r\n", "\n", "\r"] {
            for option in ["root", "user", "password"] {
                let (err, _) = read(option, &format!("/secret{end}DELE x"), "a");
                assert!(err.contains("CR or LF"), "{option}: {err}");
            }
            let (err, _) = read("password", "p", &format!("a{end}DELE b"));
            assert!(err.contains("CR or LF"), "{err}");
        }
        // Without one the file is asked for.
        let (err, commands) = read("password", "p, with spaces", "a");
        assert!(!err.contains("CR or LF"), "{err}");
        assert!(commands.iter().any(|c| c == "RETR a"), "{commands:?}");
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
