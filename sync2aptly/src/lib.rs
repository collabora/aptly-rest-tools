use backoff::{Error as BackoffError, ExponentialBackoff};
use chrono::Utc;
use color_eyre::{
    eyre::{bail, ensure, eyre, Context},
    Report, Result,
};
use debian_packaging::package_version::PackageVersion;
use futures::{future::BoxFuture, stream::FuturesUnordered, Future, FutureExt, StreamExt};
use http::StatusCode;
use once_cell::sync::OnceCell;
use reqwest::Client;
use serde::{Deserialize, Serialize};
use std::{
    collections::{hash_map::Entry, BTreeMap, BTreeSet, HashMap, HashSet},
    fmt::Display,
    path::{Path, PathBuf},
    sync::{Arc, RwLock},
};
use tempfile::tempfile;
use tokio::{
    fs::File,
    io::{AsyncSeekExt, AsyncWriteExt},
};
use tracing::{debug, error, info, warn};
use url::Url;

use aptly_rest::{
    api::{files::UploadFiles, packages},
    dsc::DscFile,
    key::AptlyKey,
    AptlyRest, AptlyRestError,
};

#[derive(Clone, Debug, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub struct PackageName {
    name: Arc<String>,
}

impl PackageName {
    fn new(name: String) -> Self {
        Self {
            name: Arc::new(name),
        }
    }

    #[allow(dead_code)]
    fn name(&self) -> &str {
        self.name.as_ref()
    }
}

impl std::fmt::Display for PackageName {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.name.fmt(f)
    }
}

impl From<String> for PackageName {
    fn from(s: String) -> Self {
        PackageName::new(s)
    }
}

impl From<&str> for PackageName {
    fn from(s: &str) -> Self {
        PackageName::new(s.to_string())
    }
}

#[derive(Clone, Debug, Default)]
pub struct AptlyPackage {
    keys: BTreeSet<AptlyKey>,
}

impl AptlyPackage {
    pub fn new() -> Self {
        AptlyPackage::default()
    }

    pub fn push(&mut self, key: AptlyKey) {
        self.keys.insert(key);
    }

    pub fn keys(&self) -> impl Iterator<Item = &AptlyKey> {
        self.keys.iter()
    }

    #[tracing::instrument]
    pub fn newest(&self) -> Result<&AptlyKey> {
        self.keys()
            .max_by_key(|key| key.version())
            .ok_or_else(|| eyre!("Aptly package without keys"))
    }
}

#[derive(Clone, Debug)]
pub struct AptlyContent {
    repo: String,
    // Archicture -> packages -> aptlykey
    binary_arch: HashMap<String, BTreeMap<PackageName, AptlyPackage>>,
    // Package -> list of packages
    binary_indep: BTreeMap<PackageName, AptlyPackage>,
    // PackageName -> source
    sources: BTreeMap<PackageName, AptlyPackage>,
}

impl AptlyContent {
    pub fn new_empty(repo: String) -> Self {
        Self {
            repo,
            binary_arch: Default::default(),
            binary_indep: Default::default(),
            sources: Default::default(),
        }
    }

    #[tracing::instrument]
    pub async fn new_from_aptly(aptly: &AptlyRest, repo: String) -> Result<Self> {
        let packages = aptly.repo(&repo).packages().list().await?;
        let mut content = Self::new_empty(repo);

        for p in packages {
            content.add_key(p);
        }
        Ok(content)
    }

    pub fn repo(&self) -> &str {
        &self.repo
    }

    pub fn add_key(&mut self, key: AptlyKey) {
        if key.is_binary() {
            if key.arch() == "all" {
                self.binary_indep
                    .entry(key.package().into())
                    .or_default()
                    .push(key);
            } else {
                let map = match self.binary_arch.get_mut(key.arch()) {
                    Some(v) => v,
                    None => self.binary_arch.entry(key.arch().to_string()).or_default(),
                };
                map.entry(key.package().into()).or_default().push(key);
            }
        } else {
            self.sources
                .entry(key.package().into())
                .or_default()
                .push(key);
        }
    }
}

#[derive(Debug, Clone, PartialOrd, Ord, Hash, Eq, PartialEq, Serialize, Deserialize)]
pub enum OriginLocation {
    Path(PathBuf),
    Url(Url),
}

impl OriginLocation {
    pub fn as_path(&self) -> Option<&Path> {
        if let OriginLocation::Path(path) = self {
            Some(path)
        } else {
            None
        }
    }

    pub fn as_url(&self) -> Option<&Url> {
        if let OriginLocation::Url(url) = self {
            Some(url)
        } else {
            None
        }
    }

    pub fn parent(&self) -> Option<OriginLocation> {
        match self {
            OriginLocation::Path(path) => path.parent().map(|p| OriginLocation::Path(p.to_owned())),
            OriginLocation::Url(url) => {
                let mut new_url = url.clone();
                {
                    let mut segments = new_url.path_segments_mut().ok()?;
                    segments.pop_if_empty();
                    segments.pop();
                }
                Some(OriginLocation::Url(new_url))
            }
        }
    }

    pub fn file_name(&self) -> Option<&str> {
        match self {
            OriginLocation::Path(path) => path.file_name().and_then(|f| f.to_str()),
            OriginLocation::Url(url) => url.path_segments().and_then(|mut s| s.next_back()),
        }
    }

    pub fn join(&self, child: &str) -> Result<OriginLocation> {
        match self {
            OriginLocation::Path(p) => Ok(OriginLocation::Path(p.join(child))),
            OriginLocation::Url(url) => {
                // Don't use url.join(), because that has special behavior
                // depending on whether or not the base has a trailing slash.
                // Instead, just parse and extend the path ourselves.
                let mut new_url = url.clone();
                {
                    let mut segments = new_url
                        .path_segments_mut()
                        .map_err(|()| eyre!("Invalid base URL"))?;
                    segments.pop_if_empty();
                    for part in child.strip_prefix('/').unwrap_or(child).split('/') {
                        segments.push(part);
                    }
                }

                Ok(OriginLocation::Url(new_url))
            }
        }
    }
}

impl Display for OriginLocation {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            OriginLocation::Path(path) => write!(f, "{}", path.display()),
            OriginLocation::Url(url) => write!(f, "{url}"),
        }
    }
}

// Unfortunately, we can't easily rely on once_cell's Lazy here, because it
// would end up with an &Result<...>, which can't be trivially handled as a
// non-ref Result<...> without cloning...which we can't do, because ErrReport
// isn't Clone.
type LazyVersionFn = Box<dyn Fn() -> Result<PackageVersion> + Send + Sync>;

pub struct LazyVersion {
    version: OnceCell<PackageVersion>,
    compute: Option<LazyVersionFn>,
}

impl LazyVersion {
    pub fn new(compute: LazyVersionFn) -> Self {
        Self {
            version: OnceCell::new(),
            compute: Some(compute),
        }
    }

    pub fn with_value(version: PackageVersion) -> Self {
        Self {
            version: OnceCell::with_value(version),
            compute: None,
        }
    }

    pub fn get(&self) -> Result<&PackageVersion> {
        self.version
            .get_or_try_init(|| self.compute.as_ref().unwrap()())
    }
}

impl std::fmt::Debug for LazyVersion {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.version.fmt(f)
    }
}

#[derive(Debug)]
pub struct OriginDeb {
    pub package: PackageName,
    pub version: LazyVersion,
    pub architecture: String,
    pub location: OriginLocation,
    pub from_source: PackageName,
    pub aptly_hash: String,
}

impl Display for OriginDeb {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.location)
    }
}

#[derive(Debug, Default)]
pub struct OriginPackage {
    debs: Vec<OriginDeb>,
}

impl OriginPackage {
    pub fn debs(&self) -> &[OriginDeb] {
        &self.debs
    }

    pub fn push(&mut self, deb: OriginDeb) {
        self.debs.push(deb)
    }

    #[tracing::instrument]
    pub fn newest(&self) -> Result<&OriginDeb> {
        let mut n = self
            .debs
            .first()
            .ok_or_else(|| eyre!("No debs in package"))?;
        for deb in &self.debs[1..] {
            if deb.version.get()? > n.version.get()? {
                n = deb;
            }
        }

        Ok(n)
    }
}

#[derive(Debug)]
pub struct OriginDsc {
    pub package: PackageName,
    pub version: PackageVersion,
    pub dsc_location: OriginLocation,
    pub files: Vec<DscFile>,
    pub aptly_hash: String,
}

#[derive(Debug, Default)]
pub struct OriginSource {
    sources: Vec<OriginDsc>,
}

impl OriginSource {
    pub fn push(&mut self, dsc: OriginDsc) {
        self.sources.push(dsc)
    }

    pub fn sources(&self) -> &[OriginDsc] {
        &self.sources
    }

    #[tracing::instrument]
    pub fn newest(&self) -> Result<&OriginDsc> {
        self.sources
            .iter()
            .max_by_key(|dsc| &dsc.version)
            .ok_or_else(|| eyre!("No sources in package"))
    }
}

#[derive(Default)]
pub struct OriginContent {
    // architecture => { package name => binary packages }
    binary_arch: HashMap<String, BTreeMap<PackageName, OriginPackage>>,
    // package name => binary package
    binary_indep: BTreeMap<PackageName, OriginPackage>,
    // package name -> source package
    sources: BTreeMap<PackageName, OriginSource>,
}

#[derive(Default)]
pub struct OriginContentBuilder {
    content: OriginContent,
}

impl OriginContentBuilder {
    pub fn new() -> Self {
        Default::default()
    }

    #[tracing::instrument(skip_all)]
    pub fn add_dsc(&mut self, dsc: OriginDsc) {
        self.content
            .sources
            .entry(dsc.package.clone())
            .or_default()
            .push(dsc);
    }

    #[tracing::instrument(skip_all)]
    pub fn add_deb(&mut self, deb: OriginDeb) {
        let dest = if deb.architecture == "all" {
            &mut self.content.binary_indep
        } else {
            self.content
                .binary_arch
                .entry(deb.architecture.to_string())
                .or_default()
        };

        dest.entry(deb.package.clone()).or_default().push(deb);
    }

    pub fn build(self) -> OriginContent {
        self.content
    }
}

#[async_trait::async_trait]
trait Syncer: Send {
    type Origin;
    // Packages only in the origin
    async fn add(
        &self,
        name: &PackageName,
        origin: &Self::Origin,
        actions: &mut SyncActions,
    ) -> Result<()>;
    //  Sync between the origin and aptly
    async fn sync(
        &self,
        name: &PackageName,
        origin: &Self::Origin,
        aptly: &AptlyPackage,
        actions: &mut SyncActions,
    ) -> Result<()>;
}

struct BinaryDepSyncer;

#[async_trait::async_trait]
impl Syncer for BinaryDepSyncer {
    type Origin = OriginPackage;

    #[tracing::instrument(skip_all)]
    async fn add(
        &self,
        _name: &PackageName,
        origin: &Self::Origin,
        actions: &mut SyncActions,
    ) -> Result<()> {
        let origin_newest = origin.newest()?;
        actions.add_deb(origin_newest)?;
        Ok(())
    }

    #[tracing::instrument(skip_all)]
    async fn sync(
        &self,
        name: &PackageName,
        origin: &Self::Origin,
        aptly: &AptlyPackage,
        actions: &mut SyncActions,
    ) -> Result<()> {
        // Simple case just one package on both sides
        let origin_newest = origin.newest()?;
        let aptly_newest = aptly.newest()?;

        let mut keep_aptly_newest = true;

        if origin_newest.version.get()? < aptly_newest.version() {
            warn!("{} older than {} in aptly", origin_newest, aptly_newest);
        } else if origin_newest.aptly_hash != aptly_newest.hash() {
            debug!("== Changes for {} ==", name);
            actions.add_deb(origin_newest)?;
            keep_aptly_newest = false;
        }

        for key in aptly.keys().cloned() {
            if !(keep_aptly_newest && key.hash() == aptly_newest.hash()) {
                actions.remove_aptly(key);
            }
        }
        Ok(())
    }
}

struct BinaryInDepSyncer;

#[async_trait::async_trait]
impl Syncer for BinaryInDepSyncer {
    type Origin = OriginPackage;

    #[tracing::instrument(skip_all)]
    async fn add(
        &self,
        _name: &PackageName,
        origin: &Self::Origin,
        actions: &mut SyncActions,
    ) -> Result<()> {
        // Only add the newest arch all package; Potential future update could be to add one deb
        // for each *version*
        let origin_newest = origin.newest()?;
        actions.add_deb_with_options(
            origin_newest,
            &AddDebOptions {
                match_existing: MatchPoolPackageBy::KeyOrFilename,
            },
        )?;
        Ok(())
    }

    #[tracing::instrument(skip_all)]
    async fn sync(
        &self,
        name: &PackageName,
        origin: &Self::Origin,
        aptly: &AptlyPackage,
        actions: &mut SyncActions,
    ) -> Result<()> {
        // Common case,  all arch all are from a single source package so what should be published
        // is a package equal to a version of the newest source package version.
        //
        // cornercase; arch all package is provided by multiple source packages; e.g. during a
        // transition.
        //
        // Only put newer stuff in aptly; but then build id's?
        // sort per version
        // aptly should have one arch all for each version
        //
        // sort by (source, version) => all package
        //   for each (source, version) check for a matching package in aptly
        //     -> common fast if all source packages are the same
        //
        //   if match not found check if source version is *newer* then all aptly version; if
        //   so add it
        //      -> common when doing a package update
        //
        //   if not fall back checking the exact version
        //   get the exact version of the .deb as it may have an epoch which means it's newer
        //     -> shortcut if aptly has no epoch and changes version matches?
        //
        debug!("=== Changes for {} ===", name);
        let mut keep_in_aptly = Vec::new();

        let origin_by_version = origin.debs().iter().try_fold(
            HashMap::new(),
            |mut acc, d| -> Result<HashMap<(&PackageName, &PackageVersion), Vec<&OriginDeb>>> {
                acc.entry((&d.from_source, d.version.get()?))
                    .or_default()
                    .push(d);
                Ok(acc)
            },
        )?;

        for ((source_name, version), debs) in origin_by_version.iter() {
            debug!(
                "=== Changes for source {}, version {} ===",
                source_name, version
            );
            // If there is a matching hash this version already available in aptly so no further
            // action needed
            if let Some(found) = debs
                .iter()
                .find_map(|p| aptly.keys().find(|a| a.hash() == p.aptly_hash))
            {
                debug!("Keeping {} as it matches a hash in origin", found);
                keep_in_aptly.push(found);
                continue;
            }

            // Assuming all builds from the same source version will have the same version of the
            // package
            let deb_version = debs[0].version.get()?;
            // If version is newer than everything in aptly add the package
            if aptly.keys().all(|a| a.version() < deb_version) {
                actions.add_deb_with_options(
                    debs[0],
                    &AddDebOptions {
                        match_existing: MatchPoolPackageBy::KeyOrFilename,
                    },
                )?;
                continue;
            }

            // If any of the aptly keys match the exact package version, then happiness?
            if let Some(found) = aptly.keys().find(|a| a.version() == deb_version) {
                debug!("Keeping {} as it matches a version in origin", found);
                keep_in_aptly.push(found);
            }
        }

        let origin_newest = &origin.newest()?.version.get()?;
        for a in aptly.keys().filter(|key| !keep_in_aptly.contains(key)) {
            if a.version() < origin_newest {
                actions.remove_aptly(a.clone());
            } else {
                debug!("Keeping {} as it was newer than anything in origin", a);
            }
        }

        Ok(())
    }
}

struct SourceSyncer;

#[async_trait::async_trait]
impl Syncer for SourceSyncer {
    type Origin = OriginSource;

    #[tracing::instrument(skip_all)]
    async fn add(
        &self,
        _name: &PackageName,
        origin: &Self::Origin,
        actions: &mut SyncActions,
    ) -> Result<()> {
        actions.add_dsc(origin.newest()?)?;
        Ok(())
    }

    #[tracing::instrument(skip_all)]
    async fn sync(
        &self,
        _name: &PackageName,
        origin: &Self::Origin,
        aptly: &AptlyPackage,
        actions: &mut SyncActions,
    ) -> Result<()> {
        // TODO let aptly keep all source version referred to by changes files? Though this would
        // need to account for build suffixes in some way

        // Simple case just one package on both sides
        let d = &origin.newest()?;
        let a = aptly.keys().next().unwrap();

        if d.aptly_hash != a.hash() {
            // TODO make sure version is upgraded
            actions.remove_aptly(a.clone());
            actions.add_dsc(d)?;
        }

        Ok(())
    }
}

#[derive(
    Debug, Default, Clone, Copy, PartialOrd, Ord, Hash, Eq, PartialEq, Serialize, Deserialize,
)]
pub enum MatchPoolPackageBy {
    #[default]
    KeyOnly,
    KeyOrFilename,
}

#[derive(Debug, Clone, PartialOrd, Ord, Hash, Eq, PartialEq, Serialize, Deserialize)]
pub enum SyncAction {
    AddDeb {
        key: AptlyKey,
        location: OriginLocation,
        match_existing: MatchPoolPackageBy,
    },
    AddDsc {
        key: AptlyKey,
        dsc_location: OriginLocation,
        referenced_locations: Vec<OriginLocation>,
    },
    AddPoolPackage(AptlyKey),
    RemoveAptly(AptlyKey),
}

#[derive(Debug, Hash, PartialEq, Eq)]
struct PoolPackage {
    key: AptlyKey,
    filename: String,
}

#[derive(Clone, Debug)]
pub struct PoolPackagesCache {
    aptly: AptlyRest,
    packages_by_name: Arc<RwLock<HashMap<String, HashSet<PoolPackage>>>>,
}

impl PoolPackagesCache {
    pub fn new(aptly: AptlyRest) -> Self {
        Self {
            aptly,
            packages_by_name: Default::default(),
        }
    }

    #[tracing::instrument(skip_all)]
    async fn load_packages(&self, package_names: impl Iterator<Item = &str>) -> Result<()> {
        let query_parts = {
            let mut packages_by_name = self.packages_by_name.write().unwrap();
            package_names
                .filter(|name| match packages_by_name.entry((*name).to_owned()) {
                    e @ Entry::Vacant(_) => {
                        e.or_default();
                        true
                    }
                    Entry::Occupied(_) => false,
                })
                .collect::<Vec<_>>()
        };

        // Querying for all the packages results in a URL that is far too long
        // (over the 65k limit set by reqwest), so split it into 1k packages per
        // query.
        const CHUNK_SIZE: usize = 1000;

        for chunk in query_parts.chunks(CHUNK_SIZE) {
            let query = chunk.to_vec().join("|");
            let aptly_packages = self.aptly.packages().query(query, false).detailed().await?;

            let mut packages_by_name = self.packages_by_name.write().unwrap();

            for package in aptly_packages {
                let filename = match &package {
                    packages::Package::Source(source) => source
                        .sha256_files()
                        .iter()
                        .find(|f| f.filename().ends_with(".dsc"))
                        .ok_or_else(|| eyre!("{} is missing a .dsc", package.package()))?
                        .filename(),
                    packages::Package::Binary(binary) => binary.filename(),
                };

                packages_by_name
                    .entry(package.package().to_owned())
                    .or_default()
                    .insert(PoolPackage {
                        key: package.key().clone(),
                        filename: filename.to_owned(),
                    });
            }
        }

        Ok(())
    }

    #[tracing::instrument(skip(self))]
    fn find_matching_package(
        &self,
        key: &AptlyKey,
        location: &OriginLocation,
        match_existing: MatchPoolPackageBy,
    ) -> Result<Option<AptlyKey>> {
        let packages_by_name = self.packages_by_name.read().unwrap();
        let Some(packages) = packages_by_name.get(key.package()) else {
            return Ok(None);
        };

        if let Some(existing_package_with_hash) =
            packages.iter().find(|m| m.key.hash() == key.hash())
        {
            ensure!(
                existing_package_with_hash.key == *key,
                "Package '{location}' has same hash '{key}' as existing '{}'",
                existing_package_with_hash.key
            );
            return Ok(Some(existing_package_with_hash.key.clone()));
        }

        let filename = location
            .file_name()
            .ok_or_else(|| eyre!("Invalid location"))?;
        if let Some(existing_package_with_filename) =
            packages.iter().find(|m| m.filename == filename)
        {
            ensure!(
                match_existing == MatchPoolPackageBy::KeyOrFilename,
                "Package '{location}' already exists with different key '{}'",
                existing_package_with_filename.key,
            );
            return Ok(Some(existing_package_with_filename.key.clone()));
        }

        Ok(None)
    }

    #[tracing::instrument(skip(self))]
    fn add_package_file(&self, key: AptlyKey, location: &OriginLocation) -> Result<()> {
        let filename = location
            .file_name()
            .ok_or_else(|| eyre!("Invalid location"))?;

        let mut packages_by_name = self.packages_by_name.write().unwrap();
        let packages = packages_by_name
            .get_mut(key.package())
            .ok_or_else(|| eyre!("Tried to add file for unknown package '{}'", key.package()))?;
        packages.insert(PoolPackage {
            key,
            filename: filename.to_owned(),
        });
        Ok(())
    }
}

struct UploadTaskRunner<F: Future<Output = Result<()>>> {
    futures: FuturesUnordered<F>,
    max_parallel: u8,
}

impl<F: Future<Output = Result<()>>> UploadTaskRunner<F> {
    fn new(max_parallel: u8) -> Result<Self> {
        ensure!(
            max_parallel >= 1,
            "max_parallel value too small: {max_parallel}"
        );

        Ok(Self {
            futures: FuturesUnordered::new(),
            max_parallel,
        })
    }

    async fn push_when_space_available(&mut self, future: F) -> Result<()> {
        while self.futures.len() >= self.max_parallel as usize {
            self.futures.next().await.unwrap()?;
        }

        self.futures.push(future);
        Ok(())
    }

    fn check_finished_tasks(&mut self) -> Result<()> {
        loop {
            match self.futures.next().now_or_never() {
                Some(Some(Ok(()))) => (),
                Some(Some(Err(e))) => return Err(e),
                Some(None) | None => break,
            }
        }

        Ok(())
    }

    async fn wait_for_remaining_tasks(&mut self) -> Result<()> {
        let mut first_error = None;
        while let Some(result) = self.futures.next().await {
            if let Err(err) = result {
                if first_error.is_none() {
                    first_error = Some(err);
                }
            }
        }

        first_error.map_or(Ok(()), Err)
    }
}

#[derive(Default)]
pub struct AddDebOptions {
    pub match_existing: MatchPoolPackageBy,
}

#[derive(Default)]
pub struct UploadOptions {
    pub max_parallel: u8,
}

fn is_reqwest_error_retriable(e: &reqwest::Error) -> bool {
    !e.status().as_ref().is_some_and(StatusCode::is_client_error)
}

fn sanitize_dir_name(name: &str) -> String {
    name.replace(|c: char| !c.is_alphanumeric() && c != '-' && c != '_', "-")
}

/// Generate a unique, directory-safe upload directory name starting with `prefix`.
fn upload_dir_name(prefix: &str) -> Result<String> {
    let mut suffix = [0; 16];
    getrandom::fill(&mut suffix).wrap_err("Failed to generate random suffix")?;
    Ok(format!(
        "{}-{}-{:032x}",
        sanitize_dir_name(prefix),
        Utc::now().format("%Y%m%dT%H%M%SZ"),
        u128::from_ne_bytes(suffix)
    ))
}

#[derive(Debug)]
pub struct SyncActions {
    aptly: AptlyRest,
    repo: String,
    pool_packages: PoolPackagesCache,
    actions: Vec<SyncAction>,
    client: Client,
}

impl SyncActions {
    pub fn new(aptly: AptlyRest, repo: String, pool_packages: PoolPackagesCache) -> Self {
        Self {
            aptly,
            repo,
            pool_packages,
            actions: Vec::new(),
            client: Client::new(),
        }
    }

    pub fn add_deb(&mut self, d: &OriginDeb) -> Result<()> {
        self.add_deb_with_options(d, &Default::default())
    }

    pub fn add_deb_with_options(&mut self, d: &OriginDeb, options: &AddDebOptions) -> Result<()> {
        info!("Adding deb: {}", d.location);
        self.actions.push(SyncAction::AddDeb {
            key: AptlyKey::new(
                d.architecture.clone(),
                (*d.package.name).to_owned(),
                d.version.get()?.clone(),
                d.aptly_hash.clone(),
            ),
            location: d.location.clone(),
            match_existing: options.match_existing,
        });
        Ok(())
    }

    #[tracing::instrument(skip_all)]
    pub fn add_dsc(&mut self, d: &OriginDsc) -> Result<()> {
        info!("Add dsc: {}", d.dsc_location);

        let (dsc_parent, dsc_filename) = match (d.dsc_location.parent(), d.dsc_location.file_name())
        {
            (Some(parent), Some(filename)) => (parent, filename),
            _ => bail!("Invalid .dsc path '{}'", d.dsc_location),
        };

        let referenced_locations = d
            .files
            .iter()
            // The .dsc references itself, so make sure we remove that
            // to avoid duplicates.
            .filter(|f| f.name.as_str() != dsc_filename)
            .map(|f| dsc_parent.join(&f.name))
            .collect::<Result<Vec<_>, _>>()?;

        self.actions.push(SyncAction::AddDsc {
            key: AptlyKey::new(
                "source".to_owned(),
                (*d.package.name).to_owned(),
                d.version.clone(),
                d.aptly_hash.clone(),
            ),
            dsc_location: d.dsc_location.clone(),
            referenced_locations,
        });
        Ok(())
    }

    pub fn remove_aptly(&mut self, k: AptlyKey) {
        info!("Remove from aptly: {k}");
        self.actions.push(SyncAction::RemoveAptly(k));
    }

    pub fn actions(&self) -> &[SyncAction] {
        &self.actions
    }

    #[tracing::instrument(skip_all)]
    async fn reuse_existing_pool_packages(&mut self) -> Result<()> {
        self.pool_packages
            .load_packages(self.actions.iter().filter_map::<&str, _>(|a| match a {
                SyncAction::AddDeb { key, .. } => Some(key.package()),
                SyncAction::AddDsc { key, .. } => Some(key.package()),
                _ => None,
            }))
            .await?;

        let mut has_errors = false;

        for action in &mut self.actions {
            match action {
                SyncAction::AddDeb {
                    key: new_key,
                    location,
                    match_existing,
                } => {
                    match self.pool_packages.find_matching_package(
                        new_key,
                        location,
                        *match_existing,
                    ) {
                        Ok(Some(existing_key)) => {
                            info!("Using package '{existing_key}' for '{}'", location);
                            *action = SyncAction::AddPoolPackage(existing_key);
                        }
                        Ok(None) => (),
                        Err(err) => {
                            error!("{err:?}");
                            has_errors = true;
                        }
                    }
                }
                SyncAction::AddDsc {
                    key: new_key,
                    dsc_location,
                    ..
                } => {
                    match self.pool_packages.find_matching_package(
                        new_key,
                        dsc_location,
                        MatchPoolPackageBy::KeyOnly,
                    ) {
                        Ok(Some(existing_key)) => {
                            info!("Using package '{existing_key}' for '{}'", dsc_location);
                            *action = SyncAction::AddPoolPackage(existing_key);
                        }
                        Ok(None) => (),
                        Err(err) => {
                            error!("{err:?}");
                            has_errors = true;
                        }
                    }
                }
                _ => (),
            }
        }

        ensure!(!has_errors, "Found errors while examining package keys");
        Ok(())
    }

    #[tracing::instrument(skip_all)]
    async fn upload_file(&self, directory: String, location: &OriginLocation) -> Result<()> {
        info!("Uploading {}", location);

        let filename = location
            .file_name()
            .map(|f| f.to_owned())
            .ok_or_else(|| eyre!("Invalid location"))?;

        let file = match location {
            OriginLocation::Path(path) => File::open(path).await?,
            OriginLocation::Url(url) => {
                backoff::future::retry(ExponentialBackoff::default(), || async {
                    let mut dest =
                        File::from_std(tempfile().map_err(|e| BackoffError::permanent(e.into()))?);
                    let response = self
                        .client
                        .get(url.clone())
                        .send()
                        .await
                        .and_then(|r| r.error_for_status())
                        .map_err(|e| {
                            if is_reqwest_error_retriable(&e) {
                                warn!("Failed to download {url}: {}", e);
                                BackoffError::transient(e.into())
                            } else {
                                BackoffError::permanent(e.into())
                            }
                        })?;

                    let mut stream = response.bytes_stream();
                    while let Some(chunk) = stream.next().await {
                        let mut chunk = chunk.map_err(|e| {
                            warn!("Failed to download {url}: {}", e);
                            BackoffError::transient(e.into())
                        })?;

                        dest.write_all_buf(&mut chunk)
                            .await
                            .map_err(|e| BackoffError::permanent(e.into()))?;
                    }

                    dest.rewind()
                        .await
                        .map_err(|e| BackoffError::permanent(e.into()))?;
                    Ok::<_, BackoffError<Report>>(dest)
                })
                .await
                .wrap_err_with(|| format!("Failed to download {url}"))?
            }
        };

        backoff::future::retry(ExponentialBackoff::default(), || async {
            self.aptly
                .files()
                .directory(directory.clone())
                .upload(
                    UploadFiles::new().file(
                        filename.clone(),
                        file.try_clone()
                            .await
                            .map_err(|e| BackoffError::permanent(e.into()))?,
                    ),
                )
                .await
                .map_err::<BackoffError<Report>, _>(|e| match &e {
                    AptlyRestError::Request(r) if is_reqwest_error_retriable(r) => {
                        warn!("Failed to upload {filename}: {}", r);
                        BackoffError::transient(e.into())
                    }
                    _ => BackoffError::permanent(e.into()),
                })
        })
        .await
        .wrap_err_with(|| format!("Failed to upload {filename}"))?;

        Ok(())
    }

    /// Queue uploads for all new packages, returning the number of packages queued.
    async fn queue_uploads<'a>(
        &'a self,
        uploads: &mut UploadTaskRunner<BoxFuture<'a, Result<()>>>,
        upload_dir: &str,
    ) -> Result<usize> {
        let mut uploaded_packages = 0;

        for action in &self.actions {
            uploads.check_finished_tasks()?;

            let (key, locations, package_location) = match action {
                SyncAction::AddDeb { key, location, .. } => (key, vec![location], location),
                SyncAction::AddDsc {
                    key,
                    dsc_location,
                    referenced_locations,
                    ..
                } => (
                    key,
                    std::iter::once(dsc_location)
                        .chain(referenced_locations)
                        .collect(),
                    dsc_location,
                ),
                SyncAction::AddPoolPackage(_) | SyncAction::RemoveAptly(_) => continue,
            };

            for location in locations {
                uploads
                    .push_when_space_available(
                        self.upload_file(upload_dir.to_owned(), location).boxed(),
                    )
                    .await?;
            }

            uploaded_packages += 1;
            self.pool_packages
                .add_package_file(key.clone(), package_location)?;
        }

        Ok(uploaded_packages)
    }

    /// Upload all new packages, waiting for every started upload to finish even on failure.
    async fn upload_packages(
        &self,
        upload_dir: &str,
        upload_options: &UploadOptions,
    ) -> Result<usize> {
        let mut uploads = UploadTaskRunner::new(upload_options.max_parallel)?;
        let queued = self.queue_uploads(&mut uploads, upload_dir).await;
        let remaining = uploads.wait_for_remaining_tasks().await;
        let uploaded_packages = queued?;
        remaining?;
        Ok(uploaded_packages)
    }

    async fn add_pool_packages(&self, to_reuse: &HashSet<AptlyKey>) -> Result<()> {
        if to_reuse.is_empty() {
            return Ok(());
        }

        info!(
            "Adding {} package(s) from pool to repository...",
            to_reuse.len()
        );
        self.aptly.repo(&self.repo).packages().add(to_reuse).await?;
        info!("Complete.");
        Ok(())
    }

    /// Upload new packages and add reused pool packages, returning the number of uploaded packages.
    async fn prepare_import(
        &self,
        upload_dir: &str,
        upload_options: &UploadOptions,
        to_reuse: &HashSet<AptlyKey>,
    ) -> Result<usize> {
        let uploaded_packages = self.upload_packages(upload_dir, upload_options).await?;
        self.add_pool_packages(to_reuse).await?;
        Ok(uploaded_packages)
    }

    #[tracing::instrument(skip(self))]
    async fn remove_upload_dir(&self, upload_dir: &str) {
        if let Err(err) = self
            .aptly
            .files()
            .directory(upload_dir.to_owned())
            .delete()
            .await
        {
            if !matches!(&err, AptlyRestError::Request(inner) if inner.status() == Some(StatusCode::NOT_FOUND))
            {
                warn!("Failed to clean up upload directory: {err}");
            }
        }
    }

    /// Import the uploaded packages; aptly removes the directory once it has been processed.
    #[tracing::instrument(skip(self), err(level = "warn"))]
    async fn import_upload_dir(&self, upload_dir: &str, uploaded_packages: usize) -> Result<()> {
        info!(
            "Adding {} newly uploaded package(s) to repository...",
            uploaded_packages
        );

        let response = self
            .aptly
            .repo(&self.repo)
            .files()
            .add_directory(upload_dir, &Default::default())
            .await
            .wrap_err_with(|| {
                format!("Import failed; upload directory {upload_dir} was retained")
            })?;
        debug!(?response);

        let warnings = response.report().warnings();
        if !warnings.is_empty() {
            warn!("Received {} warning(s):", warnings.len());
            for warning in warnings {
                warn!(?warning);
            }
        }

        if !response.failed_files.is_empty() {
            bail!(
                "Import of {} file(s) failed; upload directory {upload_dir} was retained",
                response.failed_files.len()
            );
        }

        info!("Complete.");
        Ok(())
    }

    /// Apply the actions using a uniquely named upload directory based on `upload_prefix`.
    ///
    /// Pre-import failures trigger best-effort cleanup; after an import request is sent,
    /// the directory is left to aptly, even if the request fails.
    #[tracing::instrument(skip_all)]
    pub async fn apply(&self, upload_prefix: &str, upload_options: &UploadOptions) -> Result<()> {
        if self.actions.is_empty() {
            info!("Nothing to do.");
            return Ok(());
        }

        let upload_dir = upload_dir_name(upload_prefix)?;

        let mut to_remove = HashSet::<AptlyKey>::new();
        let mut to_reuse = HashSet::<AptlyKey>::new();
        for action in &self.actions {
            match action {
                SyncAction::AddPoolPackage(key) => {
                    to_reuse.insert(key.clone());
                }
                SyncAction::RemoveAptly(key) => {
                    to_remove.insert(key.clone());
                }
                SyncAction::AddDeb { .. } | SyncAction::AddDsc { .. } => (),
            }
        }

        let uploaded_packages = match self
            .prepare_import(&upload_dir, upload_options, &to_reuse)
            .await
        {
            Ok(uploaded_packages) => uploaded_packages,
            Err(err) => {
                self.remove_upload_dir(&upload_dir).await;
                return Err(err);
            }
        };

        if uploaded_packages != 0 {
            self.import_upload_dir(&upload_dir, uploaded_packages)
                .await?;
        }

        if !to_remove.is_empty() {
            info!("Deleting {} package(s) from repository...", to_remove.len());

            self.aptly
                .repo(&self.repo)
                .packages()
                .delete(&to_remove)
                .await?;

            info!("Deletion complete.");
        }

        Ok(())
    }
}

// Calculate operation need to sync the origin into aptly
async fn sync_packages<S, O>(
    origin_iter: &mut dyn Iterator<Item = (&PackageName, &O)>,
    aptly_iter: &mut dyn Iterator<Item = (&PackageName, &AptlyPackage)>,
    syncer: &mut S,
    actions: &mut SyncActions,
) -> Result<()>
where
    S: Syncer<Origin = O>,
{
    let mut origin_iter = origin_iter.peekable();
    let mut aptly_iter = aptly_iter.peekable();
    loop {
        let (o, o_v, a, a_v) = match (origin_iter.peek(), aptly_iter.peek()) {
            (Some((o, o_v)), Some((a, a_v))) => (o, o_v, a, a_v),
            (None, Some((_, a_v))) => {
                for k in a_v.keys().cloned() {
                    actions.remove_aptly(k)
                }
                aptly_iter.next();
                continue;
            }
            (Some((o, o_v)), None) => {
                syncer.add(o, o_v, actions).await?;
                origin_iter.next();
                continue;
            }
            (None, None) => break,
        };

        match o.cmp(a) {
            std::cmp::Ordering::Less => {
                // Package in origin but not in aptly
                debug!("+ {o} - {a}");
                syncer.add(o, o_v, actions).await?;
                origin_iter.next();
            }
            std::cmp::Ordering::Equal => {
                debug!("* {o} - {a}");
                syncer.sync(o, o_v, a_v, actions).await?;
                origin_iter.next();
                aptly_iter.next();
            }
            std::cmp::Ordering::Greater => {
                // Package in aptly but not in origin (anymore)
                info!("== No longer in origin: {a} ==");
                for key in a_v.keys().cloned() {
                    actions.remove_aptly(key)
                }
                aptly_iter.next();
            }
        }
    }
    Ok(())
}

/// Calculate what needs to be done to sync from origin repos to aptly
#[tracing::instrument(skip_all)]
pub async fn sync(
    origin_content: OriginContent,
    aptly: AptlyRest,
    aptly_content: AptlyContent,
    pool_packages: PoolPackagesCache,
) -> Result<SyncActions> {
    let mut actions = SyncActions::new(aptly, aptly_content.repo().to_owned(), pool_packages);
    let architectures: HashSet<_> = origin_content
        .binary_arch
        .keys()
        .chain(aptly_content.binary_arch.keys())
        .collect();

    for arch in architectures {
        let mut origin_iter: Box<dyn Iterator<Item = _>> =
            if let Some(o) = origin_content.binary_arch.get(arch) {
                Box::new(o.iter())
            } else {
                Box::new(std::iter::empty())
            };

        let mut aptly_iter: Box<dyn Iterator<Item = _>> =
            if let Some(a) = aptly_content.binary_arch.get(arch) {
                Box::new(a.iter()) as Box<dyn Iterator<Item = _>>
            } else {
                Box::new(std::iter::empty()) as _
            };

        info!(" == Syncing {arch} ==");
        sync_packages(
            &mut origin_iter,
            &mut aptly_iter,
            &mut BinaryDepSyncer,
            &mut actions,
        )
        .await?;
    }

    info!(" == Syncing arch indep packages == ");
    sync_packages(
        &mut origin_content.binary_indep.iter(),
        &mut aptly_content.binary_indep.iter(),
        &mut BinaryInDepSyncer,
        &mut actions,
    )
    .await?;

    info!(" == Syncing sources == ");
    sync_packages(
        &mut origin_content.sources.iter(),
        &mut aptly_content.sources.iter(),
        &mut SourceSyncer,
        &mut actions,
    )
    .await?;

    info!(" == Looking for existing packages in the pool ==");
    actions.reuse_existing_pool_packages().await?;

    info!(" == Actions calculated == ");

    Ok(actions)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};
    use wiremock::{
        matchers::{method, path_regex},
        Mock, MockServer, ResponseTemplate,
    };

    #[test]
    fn upload_directory_name_is_safe_and_distinct() {
        assert_eq!(
            sanitize_dir_name("apt2aptly-foo/bar.baz_qux"),
            "apt2aptly-foo-bar-baz_qux"
        );
        let name = upload_dir_name("apt2aptly-foo/bar").unwrap();
        let rest = name.strip_prefix("apt2aptly-foo-bar-").unwrap();
        let (time, suffix) = rest.split_once('-').unwrap();
        assert!(chrono::NaiveDateTime::parse_from_str(time, "%Y%m%dT%H%M%SZ").is_ok());
        assert_eq!(suffix.len(), 32);
        assert!(suffix.chars().all(|c| c.is_ascii_hexdigit()));
        assert_ne!(
            upload_dir_name("obs2aptly").unwrap(),
            upload_dir_name("obs2aptly").unwrap()
        );
    }

    fn actions_for_file(server: &MockServer, path: PathBuf) -> SyncActions {
        let aptly = AptlyRest::new(server.uri().parse().unwrap());
        let pool = PoolPackagesCache::new(aptly.clone());
        pool.packages_by_name
            .write()
            .unwrap()
            .insert("example".to_owned(), HashSet::new());
        let mut actions = SyncActions::new(aptly, "repo".to_owned(), pool);
        actions.actions.push(SyncAction::AddDeb {
            key: "Pamd64 example 1.0 abcd".parse().unwrap(),
            location: OriginLocation::Path(path),
            match_existing: MatchPoolPackageBy::KeyOnly,
        });
        actions
    }

    async fn mount_upload(server: &MockServer, delay: Duration) {
        Mock::given(method("POST"))
            .and(path_regex(r"^/api/files/[^/]+$"))
            .respond_with(ResponseTemplate::new(200).set_delay(delay))
            .mount(server)
            .await;
    }

    #[tokio::test]
    async fn successful_import_uses_distinct_directories_without_deleting() {
        let server = MockServer::start().await;
        mount_upload(&server, Duration::ZERO).await;
        Mock::given(method("POST"))
            .and(path_regex(r"^/api/repos/repo/file/[^/]+$"))
            .respond_with(ResponseTemplate::new(200).set_body_raw(
                r#"{"FailedFiles":[],"Report":{"Warnings":[],"Added":[],"Removed":[]}}"#,
                "application/json",
            ))
            .expect(2)
            .mount(&server)
            .await;
        let file = tempfile::NamedTempFile::new().unwrap();
        let actions = actions_for_file(&server, file.path().to_owned());
        let opts = UploadOptions { max_parallel: 2 };
        actions.apply("apt2aptly-dist", &opts).await.unwrap();
        actions.apply("apt2aptly-dist", &opts).await.unwrap();
        let requests = server.received_requests().await.unwrap();
        assert_eq!(requests.len(), 4);
        let dirs: Vec<_> = requests
            .iter()
            .filter(|r| r.url.path().starts_with("/api/files/"))
            .map(|r| r.url.path().rsplit('/').next().unwrap())
            .collect();
        assert_eq!(dirs.len(), 2);
        assert_ne!(dirs[0], dirs[1]);
        for dir in dirs {
            assert!(dir.starts_with("apt2aptly-dist-"));
            assert!(requests
                .iter()
                .any(|r| r.url.path() == format!("/api/repos/repo/file/{dir}")
                    && !r.url.query_pairs().any(|(key, _)| key == "noRemove")));
        }
    }

    #[tokio::test]
    async fn upload_failure_waits_for_other_uploads_then_cleans_up() {
        let server = MockServer::start().await;
        mount_upload(&server, Duration::from_millis(200)).await;
        Mock::given(method("DELETE"))
            .and(path_regex(r"^/api/files/[^/]+$"))
            .respond_with(ResponseTemplate::new(200))
            .expect(1)
            .mount(&server)
            .await;
        let file = tempfile::NamedTempFile::new().unwrap();
        let mut actions = actions_for_file(&server, file.path().to_owned());
        actions.actions.push(SyncAction::AddDeb {
            key: "Pamd64 example 1.0 dcba".parse().unwrap(),
            location: OriginLocation::Path(file.path().with_extension("missing")),
            match_existing: MatchPoolPackageBy::KeyOnly,
        });
        let start = Instant::now();
        assert!(actions
            .apply("obs2aptly", &UploadOptions { max_parallel: 2 })
            .await
            .is_err());
        assert!(start.elapsed() >= Duration::from_millis(200));
        let requests = server.received_requests().await.unwrap();
        assert_eq!(requests.len(), 2);
        assert_eq!(requests[0].url.path(), requests[1].url.path());
        assert_eq!(requests[1].method.as_str(), "DELETE");
    }

    #[tokio::test]
    async fn import_errors_keep_directory_and_report_its_name() {
        for body in [
            None,
            Some(
                r#"{"FailedFiles":["example.deb"],"Report":{"Warnings":[],"Added":[],"Removed":[]}}"#,
            ),
        ] {
            let server = MockServer::start().await;
            mount_upload(&server, Duration::ZERO).await;
            let response = match body {
                Some(body) => ResponseTemplate::new(200).set_body_raw(body, "application/json"),
                None => ResponseTemplate::new(500),
            };
            Mock::given(method("POST"))
                .and(path_regex(r"^/api/repos/repo/file/[^/]+$"))
                .respond_with(response)
                .expect(1)
                .mount(&server)
                .await;
            let file = tempfile::NamedTempFile::new().unwrap();
            let actions = actions_for_file(&server, file.path().to_owned());
            let err = actions
                .apply("obs2aptly", &UploadOptions { max_parallel: 1 })
                .await
                .unwrap_err();
            let requests = server.received_requests().await.unwrap();
            assert_eq!(requests.len(), 2);
            let dir = requests[0].url.path().rsplit('/').next().unwrap();
            assert!(err.to_string().contains(dir));
            assert!(dir.starts_with("obs2aptly-"));
            assert_eq!(
                requests[1].url.path(),
                format!("/api/repos/repo/file/{dir}")
            );
        }
    }

    #[tokio::test]
    async fn pool_add_failure_cleans_up_uploaded_files() {
        let server = MockServer::start().await;
        mount_upload(&server, Duration::ZERO).await;
        Mock::given(method("POST"))
            .and(path_regex(r"^/api/repos/repo/packages$"))
            .respond_with(ResponseTemplate::new(400))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("DELETE"))
            .and(path_regex(r"^/api/files/[^/]+$"))
            .respond_with(ResponseTemplate::new(200))
            .expect(1)
            .mount(&server)
            .await;
        let file = tempfile::NamedTempFile::new().unwrap();
        let mut actions = actions_for_file(&server, file.path().to_owned());
        actions.actions.push(SyncAction::AddPoolPackage(
            "Pamd64 example 1.0 abcd".parse().unwrap(),
        ));
        assert!(actions
            .apply("obs2aptly", &UploadOptions { max_parallel: 1 })
            .await
            .is_err());
        let requests = server.received_requests().await.unwrap();
        assert_eq!(requests.len(), 3);
        assert_eq!(requests[0].url.path(), requests[2].url.path());
        assert_eq!(requests[2].method.as_str(), "DELETE");
    }
}
