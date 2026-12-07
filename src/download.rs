use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    path::{Path, PathBuf},
    sync::{
        Arc, LazyLock, OnceLock,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use anyhow::{Context, Result, anyhow};
use indicatif::{ProgressBar, ProgressFinish};
use log::{debug, trace, warn};
use rbx_types::Variant;
use regex::Regex;
use reqwest::Url;
use strum::IntoEnumIterator;
use tokio::{
    fs::{self, File},
    io::{AsyncReadExt, AsyncWriteExt, BufWriter},
    task::{JoinSet, spawn_blocking},
};

use crate::{
    api::{AssetType, Client},
    cli::DownloadOptions,
    progress::{Progress, message},
    state::{Downloaded, Reference, Source, State, StateAsset, Version},
};

pub const BAR_TICK_RATE: Duration = Duration::from_millis(50);
const TEMP_FILE_EXTENSION: &'static str = "temp";
const SUPPORTED_REFERENCE_EXTENSIONS: [&'static str; 4] = ["rbxl", "rbxlx", "rbxm", "rbxmx"];
const REFERENCE_REGEX: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"rbxassetid:\/\/(\d+)(?:&version=(\d+))?").unwrap());

/// Util to run `tasks` on `concurrent` workers that call `worker` with `progress, client, bar, task`.
/// Handles creating & updating `overall` progress.
/// `bar` is provided and shared for a worker to prevent flicking/reordering of bars.
async fn run_concurrent_with_progress<T, W, WFut, R>(
    progress: Arc<Progress>,
    client: Arc<Client>,
    concurrent: usize,
    overall_message: &str,
    overall_extra: usize,
    tasks: Vec<T>,
    worker: W,
) -> Result<Vec<R>>
where
    T: Clone + Send + Sync + 'static,
    W: Fn(Arc<Progress>, Arc<Client>, Arc<ProgressBar>, T) -> WFut + Send + Sync + 'static,
    R: std::fmt::Debug + Send + Sync + 'static,
    WFut: Future<Output = Result<R>> + Send + Sync + 'static,
{
    let concurrent = concurrent.min(tasks.len());
    let mut set: JoinSet<Result<()>> = JoinSet::new();
    let next = Arc::new(AtomicUsize::new(0));
    let worker = Arc::new(worker);
    let tasks = Arc::new(tasks);
    let results: Arc<Vec<OnceLock<R>>> =
        Arc::new((0..tasks.len()).map(|_| OnceLock::new()).collect());

    trace!(
        "Starting \"{overall_message}\" with {concurrent} workers for {} tasks",
        tasks.len()
    );

    let overall = progress
        .add_bar((tasks.len() + overall_extra) as u64, true, false)
        .with_message(overall_message.to_owned())
        .with_position(overall_extra as u64)
        .with_finish(ProgressFinish::AndLeave);
    overall.enable_steady_tick(BAR_TICK_RATE);

    for _ in 0..concurrent {
        let progress = progress.clone();
        let client = client.clone();
        let next = next.clone();
        let worker = worker.clone();
        let tasks = tasks.clone();
        let results = results.clone();
        let overall = overall.clone();
        set.spawn(async move {
            let bar = Arc::new(progress.add_spinner(false));
            bar.enable_steady_tick(BAR_TICK_RATE);
            loop {
                let i = next.fetch_add(1, Ordering::Relaxed);
                if i >= tasks.len() {
                    // No more work to do
                    break;
                }

                let task = tasks[i].clone();

                // Reset bar
                bar.set_position(0);
                bar.set_elapsed(Duration::ZERO);

                let result = worker(progress.clone(), client.clone(), bar.clone(), task).await?;
                results[i].set(result).unwrap();
                overall.inc(1);
            }
            bar.finish_and_clear();

            Ok(())
        });
    }

    while let Some(res) = set.join_next().await {
        res??
    }

    trace!(
        "Finished \"{overall_message}\" with {concurrent} workers for {} tasks",
        tasks.len()
    );

    let results = Arc::try_unwrap(results)
        .unwrap()
        .into_iter()
        .map(|result| result.into_inner().unwrap())
        .collect();
    Ok(results)
}

/// Discovers asset ids of a certain type
async fn discover_asset_ids_of_type(
    client: &Client,
    spinner: &ProgressBar,
    asset_type: &AssetType,
    group_id: Option<u64>,
) -> Result<Vec<u64>> {
    // Discover assets
    // Place versions have a special endpoint that includes publish notes
    message!(spinner, "Discovering asset ids for {asset_type}");

    let mut assets = Vec::new();
    let mut next_page_cursor = None;
    loop {
        let page = client
            .get_assets_page(asset_type, group_id, next_page_cursor)
            .await
            .context("Failed to get asset ids page")?;
        trace!(
            "Got assets page with {} results, nextCursor: {}",
            page.data.len(),
            page.next_page_cursor.clone().unwrap_or("None".to_owned())
        );

        assets.extend(page.data.iter().map(|asset| asset.asset_id));
        next_page_cursor = page.next_page_cursor.clone();
        spinner.set_message(format!(
            "Discovering asset ids for {asset_type} | {} fetched",
            assets.len()
        ));

        if next_page_cursor.is_none() {
            break;
        }
    }

    Ok(assets)
}

/// Gets all the assets for a set of types
async fn discover_all_asset_ids(
    progress: Arc<Progress>,
    client: Arc<Client>,
    state: &mut State,
    asset_types: Vec<AssetType>,
    group_id: Option<u64>,
) -> Result<()> {
    // If ids already fetched, no work to be done
    if !state.ids.is_empty() {
        return Ok(());
    }

    // Have to fetch each type separately
    debug!("Discovering asset ids for {} types", asset_types.len());

    // Ideally we've use concurrency here, but the endpoint is 1/s ratelimit so we adding concurrency just creates a thundering herd problem
    let spinner = progress.add_spinner(true);
    spinner.enable_steady_tick(BAR_TICK_RATE);
    let mut all_ids = BTreeSet::new();
    for asset_type in asset_types {
        let ids = discover_asset_ids_of_type(&client, &spinner, &asset_type, group_id).await?;
        if ids.len() > 0 {
            progress.print(format!(
                "Discovered {} asset ids for {}",
                ids.len(),
                asset_type
            ));
        }
        all_ids.extend(ids);
    }

    progress.print_primary(format!("Discovered {} asset ids", all_ids.len()));

    // Save ids
    state.ids = all_ids;
    state.save().context("Failed to save state")?;

    Ok(())
}

/// Gets a single asset
async fn get_asset(client: &Client, spinner: &ProgressBar, id: u64) -> Result<StateAsset> {
    // Get asset information
    message!(spinner, "Fetching {id}");
    let asset = client
        .asset(id)
        .await
        .with_context(|| format!("Failed to fetch {id} - make sure the id is correct"))?;

    let universe = match asset.asset_type {
        AssetType::Place => {
            // We fetch universe_id to confirm universe exists for places
            message!(spinner, "Getting universe id for place {id}");
            let universe_id = async {
                let response = client.universe_containing_place(id).await?;
                response
                    .universe_id
                    .ok_or_else(|| anyhow!("universe_id returned was undefined"))
            }
            .await
            .context("Failed to get universe id for place - make sure the id is correct")?;
            debug!("Got universe_id={universe_id}");

            message!(spinner, "Getting universe {id}");
            let universe = client
                .universe(universe_id)
                .await
                .with_context(|| format!("Failed to fetch universe {universe_id}"))?;
            debug!("Got universe {universe_id} \"{}\"", universe.display_name);

            Some(universe)
        }
        _ => {
            // Otherwise, no universe id
            None
        }
    };

    let place = if asset.asset_type == AssetType::Place {
        message!(spinner, "Getting place {id}");
        let place = client
            .place(universe.as_ref().unwrap().universe_id(), id)
            .await
            .with_context(|| format!("Failed to fetch place {id}"))?;
        debug!("Got place {id} \"{}\"", place.display_name);

        Some(place)
    } else {
        None
    };

    if let AssetType::Other(asset_type) = &asset.asset_type {
        warn!("Asset {id} has unknown asset type {asset_type}");
    }

    let state_asset = StateAsset {
        asset,
        place,
        universe,
        versions: None,
        downloaded: None,
        references: None,
    };

    Ok(state_asset)
}

/// Gets all the assets that are not yet fetched
async fn get_all_assets(
    progress: Arc<Progress>,
    client: Arc<Client>,
    state: &mut State,
    options: &DownloadOptions,
) -> Result<()> {
    let to_fetch = state
        .ids
        .iter()
        .chain(
            state
                .ids_referenced
                .as_ref()
                .map_or_default(|ids_referenced| ids_referenced.iter()),
        )
        .filter(|id| !state.assets.contains_key(id))
        .copied()
        .collect::<Vec<_>>();
    trace!("Assets to fetch: {to_fetch:?}");

    // If nothing to fetch, no work to be done
    if to_fetch.len() == 0 {
        return Ok(());
    }

    // Fetch missing assets concurrently
    let num_total = state.ids.len()
        + state
            .ids_referenced
            .as_ref()
            .map(|ids_referenced| ids_referenced.len())
            .unwrap_or(0);
    let num_existing = num_total - to_fetch.len();
    debug!(
        "Fetching {} assets ({num_existing}/{} existing)",
        to_fetch.len(),
        num_total
    );
    let assets = run_concurrent_with_progress(
        progress.clone(),
        client,
        options.concurrent,
        "Fetching assets",
        num_existing,
        to_fetch,
        move |progress, client, spinner, id| async move {
            let state_asset = get_asset(&client, &spinner, id).await?;
            progress.print(format!("Fetched {state_asset:#}"));
            Ok((id, state_asset))
        },
    )
    .await?;

    progress.print_primary(format!("Fetched all {} assets", state.assets.len()));

    // Save assets
    for (id, asset) in assets {
        state.assets.insert(id, asset);
    }
    state.save().context("Failed to save state")?;

    Ok(())
}

/// Gets the versions for a specific asset
async fn get_asset_versions(
    client: &Client,
    bar: &ProgressBar,
    id: u64,
    asset_type: &AssetType,
    latest_version: u64,
    asset_display: &str,
) -> Result<BTreeMap<u64, Version>> {
    // Prepare bar
    bar.set_length(latest_version);
    bar.set_style(Progress::bar_style(false, false));

    // Get versions
    let versions = match asset_type {
        AssetType::Place => {
            // Place versions have a special endpoint that includes publish notes
            message!(bar, "Fetching place versions info for {asset_display}");

            let mut place_versions = Vec::with_capacity(latest_version as usize);
            let mut next_cursor = None;
            loop {
                let page = client
                    .place_versions_page(id, next_cursor)
                    .await
                    .context("Failed to fetch place versions info")?;
                trace!(
                    "Got place versions page with {} results, nextCursor: {}",
                    page.place_versions.len(),
                    page.next_cursor.clone().unwrap_or("None".to_owned())
                );

                bar.inc(page.place_versions.len() as u64);
                place_versions.extend(page.place_versions);
                next_cursor = page.next_cursor.clone();

                if !page.has_more {
                    break;
                }
            }

            // Version does not always have creator - this seems to happen with version 1 specifically but generalized here
            // If the version does not have a creator, the safe default is the first creator in all versions
            // Since versions are most recent to oldest, we start from back until we find a version that has a creator
            let first_creator = place_versions
                .iter()
                .rev()
                .find(|place_version| place_version.created_by.is_some())
                .map(|place_version| place_version.created_by.unwrap());
            if first_creator.is_none() {
                warn!(
                    "No version exists with a defined creator for {asset_display} - creator will not be logged"
                );
            }

            for place_version in place_versions.iter().rev() {
                if place_version.created_by.is_none() {
                    warn!(
                        "{asset_display} version {} has no defined creator, defaulting to first_creator={}",
                        place_version.version,
                        first_creator
                            .map(|first_creator| first_creator.to_string())
                            .unwrap_or("None, so will remain undefined".to_owned())
                    );
                }
            }

            place_versions
                .into_iter()
                .rev()
                .map(|place_version| (place_version.version(), Version::Place(place_version)))
                .collect()
        }
        _ => {
            // Every other type uses standard asset versions
            message!(bar, "Fetching asset versions info for {asset_display}");

            let mut asset_versions = Vec::with_capacity(latest_version as usize);
            let mut next_page_token = None;
            loop {
                let page = client
                    .asset_versions_page(id, next_page_token)
                    .await
                    .context("Failed to fetch asset versions info")?;
                trace!(
                    "Got versions page with {} results, nextPageToken: {}",
                    page.asset_versions.len(),
                    page.next_page_token.clone().unwrap_or("None".to_owned())
                );

                bar.inc(page.asset_versions.len() as u64);
                asset_versions.extend(page.asset_versions);
                next_page_token = page.next_page_token.clone();

                if next_page_token == None {
                    break;
                }
            }

            asset_versions
                .into_iter()
                .rev()
                .map(|asset_version| (asset_version.version(), Version::Asset(asset_version)))
                .collect()
        }
    };

    Ok(versions)
}

async fn get_all_versions(
    progress: Arc<Progress>,
    client: Arc<Client>,
    state: &mut State,
    options: &DownloadOptions,
) -> Result<()> {
    let to_fetch = state
        .assets
        .iter()
        .filter_map(|(id, state_asset)| {
            (state_asset.versions.is_none()
                // Only download missing versions IF more than one version OR a place (versions have additional info in these cases)
                && (state_asset.asset.revision_id() > 1 || state_asset.asset.asset_type == AssetType::Place))
            .then_some(*id)
        })
        .collect::<Vec<_>>();
    trace!("Asset versions info to fetch: {to_fetch:?}");

    // If nothing to fetch, no work to be done
    if to_fetch.len() == 0 {
        return Ok(());
    }

    // Fetch missing asset versions concurrently
    let tasks = to_fetch
        .iter()
        .map(|id| {
            let state_asset = state.assets.get(id).unwrap();
            (
                *id,
                state_asset.asset.asset_type.clone(),
                state_asset.asset.revision_id(),
                format!("{state_asset}"),
            )
        })
        .collect();
    let num_existing = state.assets.len() - to_fetch.len();
    debug!(
        "Fetching versions info for {} assets ({num_existing}/{} existing)",
        to_fetch.len(),
        state.assets.len()
    );
    let versions = run_concurrent_with_progress(
        progress.clone(),
        client,
        options.concurrent,
        "Fetching versions info",
        num_existing,
        tasks,
        move |progress, client, bar, (id, asset_type, latest_version, asset_display)| async move {
            let versions = get_asset_versions(
                &client,
                &bar,
                id,
                &asset_type,
                latest_version,
                &asset_display,
            )
            .await?;
            progress.print(format!(
                "Got asset versions info for {asset_display}: {} versions",
                versions.len()
            ));
            Ok(versions)
        },
    )
    .await?;

    progress.print_primary(format!(
        "Fetched all versions info for {} assets",
        state.assets.len()
    ));

    // Save assets
    for (id, versions) in to_fetch.iter().zip(versions) {
        state.assets.get_mut(id).unwrap().versions = Some(versions);
    }
    state.save().context("Failed to save state")?;

    Ok(())
}

/// Determines a file extension a download based on asset_type and magic header
async fn file_extension(asset_type: &AssetType, path: &Path) -> Result<&'static str> {
    let file = File::open(&path).await?;
    let mut header = Vec::with_capacity(1024);
    file.take(1024)
        .read_to_end(&mut header)
        .await
        .with_context(|| format!("Failed to read header from {}", &path.display()))?;
    let extension = match header {
        // Per rbx-dom docs, binary formats rbxl and rbxm have this magic header: https://github.com/rojo-rbx/rbx-dom/blob/master/docs/xml.md#file-structure
        header if header.starts_with(b"<roblox!") => match asset_type {
            AssetType::Place => "rbxl",
            _ => "rbxm",
        },
        // Per rbx-dom docs, xml formats rbxlx and rbxmx have this magic header: https://github.com/rojo-rbx/rbx-dom/blob/master/docs/xml.md#file-structure
        header if header.starts_with(b"<roblox") => match asset_type {
            AssetType::Place => "rbxlx",
            _ => "rbxmx",
        },
        // Per MaximumADHD's reverse engineering, meshes use proprietary format: https://devforum.roblox.com/t/roblox-filemesh-format-specification/326114
        // For sanity purposes I'm not writing a conversion for this, but if you want to this is open for PR but probably needs to be a separate project this supports
        header if header.starts_with(b"version") && asset_type == &AssetType::Mesh => "mesh",
        header => {
            let kind = infer::get(&header)
                .with_context(|| format!("Unknown header {header:?} for {asset_type}"))?;

            kind.extension()
        }
    };

    Ok(extension)
}

/// Downloads to an asset version to a file
///
/// First, contacts asset delivery to find cdn url.
/// Then, downloads to `{prefix_path}.temp` - this ensures that partial downloads are always `.temp`.
/// Next, moves to proper file extension after download is complete.
/// As such, `prefix_path` should not have an extension since it will be overridden.
///
/// Returns the final path
async fn download_asset_version(
    client: &Client,
    bar: &ProgressBar,
    id: u64,
    version: u64,
    asset_type: &AssetType,
    prefix_path: &Path,
) -> Result<PathBuf> {
    debug!("Getting asset delivery url for {id} version {version}");
    let delivery_response = client
        .asset_version_delivery(id, version)
        .await
        .context(format!(
            "Failed to get asset delivery url for version {version}"
        ))?;
    let uncompressed_length = delivery_response.uncompressed_length();

    // Make request, raw_get so content can be streamed to file
    debug!("Got delivery URL for {id} version {version}, making request");
    let mut response = client
        .raw_get("asset_download", delivery_response.location)
        .await?;

    // Use progress bar if length defined, otherwise a spinner
    if let Some(uncompressed_length) = uncompressed_length {
        bar.set_length(uncompressed_length);
        bar.set_style(Progress::bar_style(false, true))
    } else {
        bar.set_style(Progress::spinner_download_style(false))
    }
    bar.set_message(format!("Downloading to `{}`", prefix_path.display()));

    // Stream to temp path use BufWriter
    let temp_path = prefix_path.with_extension("temp");
    debug!("Start streaming content to `{}`", temp_path.display());
    {
        let file = File::create(&temp_path).await?;
        let mut writer = BufWriter::new(file);
        while let Some(item) = response.chunk().await? {
            bar.inc(item.len() as u64);
            writer.write_all(&item).await?;
        }
        writer.flush().await?;
    }
    debug!("Streamed content to {}", &temp_path.display());

    // Commit by renaming to proper extension
    let extension = file_extension(asset_type, &temp_path)
        .await
        .with_context(|| {
            format!(
                "Failed to determine file extension for {}",
                temp_path.display()
            )
        })?;
    let file_path = prefix_path.with_extension(extension);
    fs::rename(&temp_path, &file_path).await.with_context(|| {
        format!(
            "Failed to commit rename from {} to {}",
            &temp_path.display(),
            &file_path.display()
        )
    })?;
    debug!(
        "Committed content from {} to {}",
        &temp_path.display(),
        &file_path.display()
    );
    Ok(file_path)
}

/// Removes leftover temp files & returns existing file prefixes mapped to their file name
async fn remove_temp_and_get_existing(dir: &Path) -> Result<HashMap<String, String>> {
    let mut existing = HashMap::new();

    for entry in dir.read_dir()? {
        if let Ok(entry) = entry {
            let path = entry.path();

            if let Some(extension) = entry.path().extension()
                && extension == TEMP_FILE_EXTENSION
            {
                // Remove any temp files
                fs::remove_file(entry.path()).await.with_context(|| {
                    format!("Failed to remove temp file {}", entry.path().display())
                })?;
                debug!("Removed temp file {}", entry.path().display())
            } else if let Some(file_name) = path.file_name()
                && let Some(file_name) = file_name.to_str()
                && let Some(file_prefix) = path.file_prefix()
                && let Some(file_prefix) = file_prefix.to_str()
            {
                // If not a temp file, store the file prefix
                existing.insert(file_prefix.to_owned(), file_name.to_owned());
            }
        }
    }

    Ok(existing)
}

async fn download_all_assets(
    progress: Arc<Progress>,
    client: Arc<Client>,
    state: &mut State,
    options: &DownloadOptions,
) -> Result<()> {
    // Only download files within versions bounds and do not already exist
    let mut to_download = Vec::new();
    let mut num_selected = 0;
    for (id, state_asset) in &mut state.assets {
        let num_versions = match &state_asset.versions {
            Some(state_versions) => state_versions.len(),
            None => state_asset.asset.revision_id() as usize,
        };

        // An unpublished place has no versions
        if num_versions == 0 {
            continue;
        }

        // Determine path and check which versions already exist
        let downloaded_path =
            PathBuf::from(format!("{}", state_asset.asset.asset_type)).join(format!("{id}"));
        let output_path = state.output.join(&downloaded_path);
        fs::create_dir_all(&output_path).await.with_context(|| {
            format!("Failed to create directories for {}", output_path.display())
        })?;
        if state_asset.downloaded.is_none() {
            state_asset.downloaded = Some(Downloaded {
                path: downloaded_path.to_string_lossy().to_string(),
                filenames: BTreeMap::new(),
            });
        }
        let downloaded = state_asset.downloaded.as_mut().unwrap();
        let existing = remove_temp_and_get_existing(&output_path).await?;

        let version_padding = num_versions.to_string().len();

        // Set min and max version based on first/last options
        let mut min = 1usize;
        let mut max = num_versions;
        // Only use first/last if a specified id (references must have all versions downloaded)
        if state.ids.contains(id) {
            if let Some(first) = options.first {
                max = first.get().min(num_versions);
            } else if let Some(last) = options.last {
                min = num_versions - (last.get().min(num_versions)) + 1;
            }
        }

        // Check if each version we want needs to be downloaded
        for version in min..=max {
            // Ensure this version exists (some assets have missing versions, see bug report: https://devforum.roblox.com/t/asset-with-missingduplicate-versions/5021526)
            if state_asset
                .versions
                .as_ref()
                .is_some_and(|versions| !versions.contains_key(&(version as u64)))
            {
                continue;
            }
            num_selected += 1;

            let file_prefix = format!("v{version:0version_padding$}");

            // If it doesn't exist, we need to download it
            if !existing.contains_key(&file_prefix) {
                let file_prefix_path = output_path.join(file_prefix);
                to_download.push((
                    *id,
                    version as u64,
                    state_asset.asset.asset_type.clone(),
                    file_prefix_path,
                ));
            } else {
                // Otherwise, mark downloaded since we already have the file
                downloaded
                    .filenames
                    .insert(version as u64, existing.get(&file_prefix).unwrap().clone());
            }
        }
    }
    trace!("To download: {:?}", to_download);

    // Check if already done
    let num_to_download = to_download.len();
    if num_to_download == 0 {
        return Ok(());
    }

    // Otherwise, concurrently download all versions
    let num_existing = num_selected - num_to_download;
    debug!(
        "Downloading {num_to_download} versions of {} ({num_existing}/{num_selected} existing)",
        state.assets.len(),
    );
    let downloaded_locations = run_concurrent_with_progress(
        progress.clone(),
        client,
        options.concurrent,
        "Downloading versions",
        num_existing,
        to_download,
        move |progress, client, spinner, (id, version, asset_type, file_prefix_path)| async move {
            let file_path = download_asset_version(
                &client,
                &spinner,
                id,
                version,
                &asset_type,
                &file_prefix_path,
            )
            .await?;

            progress.print(format!(
                "Downloaded {id} version {} to `{}`",
                version,
                file_path.display()
            ));

            Ok((id, version, file_path))
        },
    )
    .await?;

    progress.print_primary(format!(
        "Downloaded {num_selected} versions of {} assets to `{}`",
        state.assets.len(),
        state.output.display()
    ));

    // Save downloaded locations
    for (id, version, file_path) in downloaded_locations {
        let filenames = &mut state
            .assets
            .get_mut(&id)
            .unwrap()
            .downloaded
            .as_mut()
            .unwrap()
            .filenames;
        filenames.insert(
            version,
            file_path.file_name().unwrap().to_string_lossy().to_string(),
        );
    }
    state.save().context("Failed to save state")?;

    Ok(())
}

/// Parses Roblox uris, which can be any of:
/// - rbxassetid://123 or rbxassetid://123&version=3
/// - rbxasset://textures/SpawnLocation.png
/// - https://www.roblox.com//asset/?id=123 or https://www.roblox.com//asset/?id=123&version=3
/// - https://assetdelivery.roblox.com/v1/asset/?id=123 or https://assetdelivery.roblox.com/v1/asset/?id=123&version=3
fn uri_to_reference(uri: &str) -> Option<Reference> {
    if let Some(rest) = uri.strip_prefix("rbxassetid://") {
        let (id, rest) = rest.split_once("&").unwrap_or((rest, ""));
        Some(Reference {
            id: id.parse().unwrap(),
            version: rest
                .strip_prefix("version=")
                .map(|version| version.parse().unwrap()),
        })
    } else if uri.starts_with("rbxasset://") {
        // Ignore Roblox provided assets - see if we can fetch the resolution of these easily at some point
        None
    } else {
        match Url::parse(uri) {
            Ok(parsed) => {
                let mut pairs = parsed.query_pairs();
                let id = pairs.find_map(|(key, value)| (key == "id").then(|| value));
                let version = pairs.find_map(|(key, value)| (key == "version").then(|| value));

                if let Some(id) = id {
                    Some(Reference {
                        id: id.parse().unwrap(),
                        version: version.as_ref().map(|version| version.parse().unwrap()),
                    })
                } else {
                    warn!("Unknown uri: {uri}");
                    None
                }
            }
            Err(_) => {
                // This occurs when a hash or other invalid blob, so we can ignore it
                None
            }
        }
    }
}

/// Scans a script for references
fn scan_script_for_references(source: &str) -> Vec<Reference> {
    let mut results = Vec::new();
    for captures in REFERENCE_REGEX.captures_iter(source) {
        let id = captures.get(1).unwrap().as_str().parse().unwrap();
        let version = captures
            .get(2)
            .map(|version| version.as_str().parse().unwrap());
        results.push(Reference { id, version })
    }

    results
}

async fn extract_asset_references(
    spinner: &ProgressBar,
    file_path: PathBuf,
) -> Result<HashSet<Reference>> {
    // Ensure file is supported extension
    assert!(file_path.extension().is_some_and(|extension| {
        SUPPORTED_REFERENCE_EXTENSIONS
            .iter()
            .any(|supported| supported == &extension)
    }));
    spinner.set_style(Progress::spinner_style(false));

    let spinner = spinner.clone();
    spawn_blocking(move || {
        let mut results = HashSet::new();
        // We read each instance and it's properties for references
        // Asset id references are within Context properties
        // note: using std::io here since needed for rojo
        message!(spinner, "Deserializing `{}`", file_path.display());
        let file = std::fs::File::open(&file_path)?;
        let reader = std::io::BufReader::new(file);
        let dom = match file_path
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or_default()
        {
            "rbxl" | "rbxm" => rbx_binary::from_reader(reader)
                .with_context(|| format!("Failed to deserialize `{}`", file_path.display()))?,
            "rbxlx" | "rbxmx" => rbx_xml::from_reader_default(reader)
                .with_context(|| format!("Failed to deserialize `{}`", file_path.display()))?,
            e => panic!("Cannot extract references from {e}"),
        };

        message!(
            spinner,
            "Extracting references from `{}`",
            file_path.display()
        );
        for descendant in dom.descendants() {
            for (name, value) in &descendant.properties {
                match value {
                    Variant::Content(content) => {
                        if let Some(uri) = content.as_uri()
                            && let Some(reference) = uri_to_reference(uri)
                        {
                            results.insert(reference);
                        }
                    }
                    Variant::String(source)
                        if name == "Source"
                            && descendant.class.as_str().to_lowercase().ends_with("script") =>
                    {
                        results.extend(scan_script_for_references(source))
                    }
                    _ => {}
                }
            }
        }
        Ok(results)
    })
    .await?
}

async fn extract_all_asset_references(
    progress: Arc<Progress>,
    client: Arc<Client>,
    state: &mut State,
    options: &DownloadOptions,
) -> Result<()> {
    // Fetch each downloaded asset's versions' references that we do not yet have (and that is a source asset from ids, not reference)
    let to_extract: Vec<(u64, u64, PathBuf)> = state
        .assets
        .iter()
        .filter(|(id, state_asset)| state_asset.references.is_none() && state.ids.contains(id))
        .flat_map(|(id, state_asset)| {
            let downloaded = &state_asset.downloaded.as_ref().unwrap();

            downloaded
                .filenames
                .iter()
                .map(|(version, filename)| {
                    (
                        *id,
                        *version,
                        state.output.join(&downloaded.path).join(filename),
                    )
                })
                .filter(|(_, _, file_path)| {
                    file_path.extension().is_some_and(|extension| {
                        SUPPORTED_REFERENCE_EXTENSIONS
                            .iter()
                            .any(|supported| supported == &extension)
                    })
                })
        })
        .collect();
    trace!("References to extract: {to_extract:?}");

    // If nothing to extract, no work to be done
    if to_extract.len() == 0 {
        return Ok(());
    }

    // Extract references concurrently
    let num_to_extract = to_extract.len();
    debug!(
        "Extracting references for {} versions and {} assets",
        num_to_extract,
        state.assets.len()
    );
    let references = run_concurrent_with_progress(
        progress.clone(),
        client,
        options.concurrent,
        "Extracting references",
        0,
        to_extract,
        move |progress, _, spinner, (id, version, file_path)| async move {
            let references = extract_asset_references(&spinner, file_path.clone()).await?;
            progress.print(format!(
                "Got references for {} version {}: {} references in `{}`",
                id,
                version,
                references.len(),
                file_path.display(),
            ));
            Ok((id, version, references))
        },
    )
    .await?;

    // Update references
    for (id, version, references) in references {
        state
            .assets
            .get_mut(&id)
            .unwrap()
            .references
            .get_or_insert_default()
            .insert(version, references);
    }

    // Compute distinct referenced ids for use later (distinct because collecting into HashSet)
    let ids_referenced: HashSet<u64> = state
        .assets
        .values()
        .filter_map(|state_asset| state_asset.references.as_ref())
        .flat_map(|references| {
            references.values().flat_map(|version_references| {
                version_references.iter().map(|reference| reference.id)
            })
        })
        .collect();

    progress.print_primary(format!(
        "Extracted {} references from {} versions and {} assets",
        ids_referenced.len(),
        num_to_extract,
        state.assets.len()
    ));
    state.ids_referenced = Some(ids_referenced);

    // Save references
    state.save().context("Failed to save state")?;

    Ok(())
}

pub async fn download(
    progress: Arc<Progress>,
    client: Client,
    mut state: State,
    options: DownloadOptions,
) -> Result<()> {
    let State { references, .. } = state;

    let client = Arc::new(client);

    // Output resuming or preparing based on existing asset information
    let mut assets_display = if state.ids.len() > 5 {
        format!("{} assets", state.ids.len())
    } else {
        state
            .ids
            .iter()
            .map(|id| id.to_string())
            .collect::<Vec<_>>()
            .join(",")
    };
    if !state.fresh {
        progress.print_primary(format!(
            "Resuming download for {assets_display} to `{}` with references={references}",
            state.output.display()
        ));
    } else {
        match state.source {
            Source::User { user_id, .. } => {
                assets_display = format!("user {user_id}");
            }
            Source::Group { group_id, .. } => {
                assets_display = format!("group {group_id}");
            }
            _ => {}
        }
        progress.print_primary(format!(
            "Preparing download for {assets_display} to `{}` with references={references}",
            state.output.display()
        ));
    }

    match &state.source {
        Source::User {
            asset_types: filter_asset_types,
            ..
        }
        | Source::Group {
            asset_types: filter_asset_types,
            ..
        } => {
            // User/group requires an additional stage: fetch all asset ids for user/group
            let group_id = if let Source::Group { group_id, .. } = &state.source {
                Some(*group_id)
            } else {
                None
            };
            // We include asset types that are not Other, and within filter_asset_types if defined and everything otherwise, and place is not supported for groups
            let asset_types: Vec<AssetType> = AssetType::iter()
                .filter(|asset_type| asset_type != &AssetType::Other(String::new()))
                .filter(|asset_type| {
                    filter_asset_types
                        .as_ref()
                        .is_some_and(|asset_types| asset_types.contains(asset_type))
                        || filter_asset_types.is_none()
                })
                .filter(|asset_type| {
                    group_id.is_some_and(|_| asset_type != &AssetType::Place) || group_id.is_none()
                })
                .collect();
            discover_all_asset_ids(
                progress.clone(),
                client.clone(),
                &mut state,
                asset_types,
                group_id,
            )
            .await?;
        }
        Source::Ids => {}
    }

    get_all_assets(progress.clone(), client.clone(), &mut state, &options).await?;
    get_all_versions(progress.clone(), client.clone(), &mut state, &options).await?;
    download_all_assets(progress.clone(), client.clone(), &mut state, &options).await?;

    // If references is enabled, all rbxl/rbxm assets need to be scanned for asset ids (rbxassetid://1234&version=3)
    if references {
        extract_all_asset_references(progress.clone(), client.clone(), &mut state, &options)
            .await?;
        let num_references = state.ids_referenced.as_ref().unwrap().len();
        if num_references > 0 {
            progress.print_primary(format!(
                "Found {num_references} references, resuming download",
            ));
            get_all_assets(progress.clone(), client.clone(), &mut state, &options).await?;
            get_all_versions(progress.clone(), client.clone(), &mut state, &options).await?;
            download_all_assets(progress.clone(), client.clone(), &mut state, &options).await?;
        }
    }

    progress.print_primary(format!(
        "All {} versions of {} assets can be found in `{}`",
        state
            .assets
            .values()
            .map(|state_asset| state_asset
                .downloaded
                .as_ref()
                .map_or_default(|downloaded| downloaded.filenames.len()))
            .sum::<usize>(),
        state.assets.len(),
        state.output.display(),
    ));

    Ok(())
}
