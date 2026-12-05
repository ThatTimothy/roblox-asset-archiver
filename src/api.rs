use std::{
    collections::HashMap,
    fmt::Display,
    sync::Arc,
    time::{Duration, Instant},
};

use log::{trace, warn};
use reqwest::{IntoUrl, Method, Request, Response, StatusCode, Url, header::HeaderMap};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use strum::{EnumIter, EnumString};
use tokio::{
    sync::{Mutex, OwnedMutexGuard},
    time::sleep,
};

const API_BASE: &'static str = "https://apis.roblox.com";
const ITEMCONFIGURATION_BASE: &'static str = "https://itemconfiguration.roblox.com";
const API_HOSTS: [&'static str; 2] = ["apis.roblox.com", "itemconfiguration.roblox.com"];

#[derive(Deserialize, Debug)]
pub struct APICodeMessageError {
    pub code: i64,
    pub message: String,
}

/// Represents the two types of possible API errors
///
/// Docs: https://create.roblox.com/docs/cloud/reference/errors
#[derive(Deserialize, Debug)]
#[serde(untagged)]
pub enum APIError {
    Gateway { errors: Vec<APICodeMessageError> },
    OpenCloud(APICodeMessageError),
}

impl Display for APIError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            APIError::Gateway { errors } => {
                for (i, error) in errors.iter().enumerate() {
                    if i > 0 {
                        write!(f, "; ")?;
                    }
                    write!(f, "{} (code {})", error.message, error.code)?;
                }
                Ok(())
            }
            APIError::OpenCloud(error) => write!(f, "{} (code {})", error.message, error.code),
        }
    }
}

#[derive(thiserror::Error, Debug)]
pub enum RequestError {
    /// Server responded with standard error format
    #[error("{error} ({status} {method} {url})")]
    Api {
        method: Method,
        url: String,
        status: StatusCode,
        headers: HeaderMap,
        error: APIError,
    },

    /// Failed to parse a response or error
    #[error("Failed to parse response {method} {url}, got body:\n{body}")]
    Parse {
        method: Method,
        url: String,
        body: String,
        #[source]
        source: serde_json::Error,
    },

    /// Generic request error
    #[error("Failed to request")]
    Request {
        method: Method,
        url: String,
        #[source]
        source: reqwest::Error,
    },
}
pub type Result<T> = std::result::Result<T, RequestError>;

#[derive(Debug)]
struct RatelimitBucket {
    pub remaining: u64,
    pub sent: u64,
    pub reset: Instant,
    pub updated: Instant,
    pub called_on_ratelimit: bool,
}

#[derive(Serialize, Debug)]
#[serde(rename_all = "camelCase")]
pub struct IntrospectRequest {
    api_key: String,
}

#[derive(Deserialize, Debug)]
#[serde(rename_all = "camelCase")]
pub struct IntrospectScope {
    pub name: String,
    pub operations: Vec<String>,
    #[serde(default)]
    pub group_ids: Vec<String>,
    #[serde(default)]
    pub user_ids: Vec<String>,
}

impl Display for IntrospectScope {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let scoped_on = self
            .group_ids
            .iter()
            .map(|group_id| format!("group {group_id}"))
            .chain(
                self.user_ids
                    .iter()
                    .map(|user_id| format!("user {user_id}")),
            )
            .collect::<Vec<_>>();
        write!(
            f,
            "{}:{}({})",
            self.name,
            self.operations.join("|"),
            if scoped_on.is_empty() {
                "all".to_owned()
            } else {
                scoped_on.join(", ")
            },
        )
    }
}

#[derive(Deserialize, Debug)]
#[serde(rename_all = "camelCase")]
pub struct IntrospectResponse {
    pub name: String,
    pub authorized_user_id: u64,
    pub scopes: Vec<IntrospectScope>,
    pub enabled: bool,
    pub expired: bool,
}

#[derive(Serialize, Deserialize, Debug)]
#[serde(rename_all = "camelCase")]
pub struct Group {
    /// Full path containing group_id: `groups/{group_id}`
    pub path: String,
    pub create_time: String,
    pub update_time: String,
    pub id: String,
    pub display_name: String,
    pub description: String,
    /// Full path containing user_id: `users/{user_id}`
    pub owner: Option<String>,
    pub member_count: u64,
    pub public_entry_allowed: bool,
    pub locked: bool,
    pub verified: bool,
}

#[derive(Deserialize, Debug)]
#[serde(rename_all = "camelCase")]
pub struct UniverseContainingPlaceResponse {
    pub universe_id: Option<u64>,
}

#[derive(Serialize, Deserialize, Debug)]
#[serde(rename_all = "camelCase")]
pub struct Universe {
    /// Full path containing universe_id: `universes/{universe_id}``
    pub path: String,
    pub display_name: String,
    pub description: String,
    pub create_time: String,
    pub update_time: String,
    /// Full path containing user_id: `users/{user_id}`
    pub user: Option<String>,
    /// Full path containing group_id: `groups/{group_id}`
    pub group: Option<String>,
}

impl Universe {
    /// Parses universe_id from [Place::path]
    pub fn universe_id(&self) -> u64 {
        self.path
            .strip_prefix("universes/")
            .expect("Malformed universe path")
            .parse()
            .expect("Malformed universe path")
    }
}

#[derive(Serialize, Deserialize, Debug)]
#[serde(rename_all = "camelCase")]
pub struct Place {
    /// Full path containing universe_id and place_id: `universes/{universe_id}/places/{place_id}`
    pub path: String,
    pub create_time: String,
    pub update_time: String,
    pub display_name: String,
    pub description: String,
    pub server_size: u64,
}

#[derive(Serialize, Deserialize, Debug)]
#[serde(rename_all = "camelCase")]
pub struct PlaceVersion {
    pub version: String,
    pub title: Option<String>,
    pub description: Option<String>,
    pub contributors: Vec<u64>,
    pub save_type: i64,
    pub is_published: bool,
    pub publish_status: i64,
    pub has_notes: bool,
    pub created_time: String,
    pub created_by: Option<u64>,
}
impl PlaceVersion {
    pub fn version(&self) -> u64 {
        self.version.parse().expect("Malformed version")
    }
}

#[derive(Deserialize, Debug)]
#[serde(rename_all = "camelCase")]
pub struct PlaceVersionsResponse {
    pub next_cursor: Option<String>,
    pub has_more: bool,
    pub place_versions: Vec<PlaceVersion>,
}

/// Represents an AssetType
///
/// Ref: https://create.roblox.com/docs/reference/engine/enums/AssetType
#[derive(Serialize, Deserialize, strum::Display, EnumString, EnumIter, PartialEq, Clone, Debug)]
#[serde(rename_all = "PascalCase")]
#[strum(serialize_all = "PascalCase")]
pub enum AssetType {
    /* Places */
    Place,

    /* Development Item Assets */
    /// Packages show up as a Model as well
    Model,
    Plugin,
    Audio,
    Decal,
    Image,
    Video,
    Mesh,
    MeshPart,
    Animation,
    FontFamily,

    /* Classic clothing avatar items */
    #[serde(alias = "Tshirt")] // some APIs give Tshirt for some reason
    TShirt,
    Shirt,
    Pants,

    /* Body avatar items */
    Hat,
    Head,
    Face,
    Gear,
    Torso,
    RightArm,
    LeftArm,
    LeftLeg,
    RightLeg,

    /* Accessory avatar items */
    HairAccessory,
    FaceAccessory,
    NeckAccessory,
    ShoulderAccessory,
    FrontAccessory,
    BackAccessory,
    WaistAccessory,
    // EarAccessory, - documented at ref above but never used, itemconfiguration treats as invalid (from my own research both of these were added but assets were never migrated over - maybe backwards compat issue?)
    // EyeAccessory, - same update and issue as EarAccessory

    /* Animation avatar items */
    /// Animation package - not to be confused with a Model package
    Package,
    ClimbAnimation,
    DeathAnimation,
    FallAnimation,
    IdleAnimation,
    JumpAnimation,
    RunAnimation,
    SwimAnimation,
    WalkAnimation,
    PoseAnimation,
    EmoteAnimation,
    MoodAnimation,

    /* Modern clothing */
    TShirtAccessory,
    ShirtAccessory,
    PantsAccessory,
    JacketAccessory,
    SweaterAccessory,
    ShortsAccessory,
    LeftShoeAccessory,
    RightShoeAccessory,
    DressSkirtAccessory,
    EyebrowAccessory,
    EyelashAccessory,
    DynamicHead,
    FaceMakeup,
    LipMakeup,
    EyeMakeup,

    AvatarBackground,

    /// Covers all unknown asset types
    #[serde(untagged)]
    #[strum(transparent)]
    Other(String),
}

#[derive(Serialize, Deserialize, Debug)]
#[serde(rename_all = "camelCase")]
pub struct AssetCreationContextCreator {
    #[serde(default)]
    pub user_id: Option<String>,
    #[serde(default)]
    pub group_id: Option<String>,
}

#[derive(Serialize, Deserialize, Debug)]
#[serde(rename_all = "camelCase")]
pub struct AssetCreationContext {
    pub asset_privacy: Option<String>,
    pub creator: AssetCreationContextCreator,
}

#[derive(Serialize, Deserialize, Debug)]
#[serde(rename_all = "camelCase")]
pub struct AssetModerationResult {
    pub moderation_state: String,
}

#[derive(Serialize, Deserialize, Debug)]
#[serde(rename_all = "camelCase")]
pub struct AssetPreview {
    pub asset: String,
    pub alt_text: String,
}

#[derive(Serialize, Deserialize, Debug)]
#[serde(rename_all = "camelCase")]
pub struct AssetSocialLink {
    pub title: String,
    pub uri: String,
}

#[derive(Serialize, Deserialize, Debug)]
#[serde(rename_all = "camelCase")]
pub struct Asset {
    pub asset_type: AssetType,
    pub asset_id: String,
    pub creation_context: AssetCreationContext,
    pub description: Option<String>,
    pub display_name: String,
    /// Full path containing asset_id: `assets/{asset_id}`
    pub path: String,
    pub revision_id: String,
    pub revision_create_time: String,
    pub moderation_result: AssetModerationResult,
    pub is_published: Option<bool>,
    pub icon: Option<String>,
    pub previews: Option<Vec<AssetPreview>>,
    pub state: String,
    pub social_link: Option<Vec<AssetSocialLink>>,
}
impl Asset {
    pub fn revision_id(&self) -> u64 {
        self.revision_id.parse().expect("Malformed revision id")
    }
}

#[derive(Deserialize, Debug)]
#[serde(rename_all = "camelCase")]
pub struct AssetDeliveryMetadata {
    pub metadata_type: i64,
    pub value: String,
}

#[derive(Deserialize, Debug)]
#[serde(rename_all = "camelCase")]
pub struct AssetDeliveryResponse {
    pub location: String,
    /// Undocumented: metadataType == 1 is the uncompressed length in bytes
    pub asset_metadatas: Option<Vec<AssetDeliveryMetadata>>,
}

impl AssetDeliveryResponse {
    /// Get the uncompressed length of the asset, if specified
    ///
    /// Relies on undocumented behavior, so no assumptions made
    pub fn uncompressed_length(&self) -> Option<u64> {
        match &self.asset_metadatas {
            Some(asset_metadatas) => asset_metadatas
                .iter()
                // metadataType == 1 is uncompressed length in bytes
                .find(|asset_metadata| asset_metadata.metadata_type == 1)
                .map(|asset_metadata| {
                    asset_metadata
                        .value
                        .parse()
                        .expect("Invalid asset attribute")
                }),
            None => None,
        }
    }
}

#[derive(Serialize, Deserialize, Debug)]
#[serde(rename_all = "camelCase")]
pub struct AssetVersion {
    pub creation_context: AssetCreationContext,
    /// Full path containing asset_id: `assets/{asset_id}/versions/{version}`
    pub path: String,
    pub moderation_result: AssetModerationResult,
    pub create_time: String,
    pub published: Option<bool>,
}

impl AssetVersion {
    pub fn version(&self) -> u64 {
        self.path
            .split("/")
            .nth(3)
            .and_then(|version| version.parse().ok())
            .expect("Malformed version path")
    }
}

#[derive(Deserialize, Debug)]
#[serde(rename_all = "camelCase")]
pub struct AssetVersionsResponse {
    pub asset_versions: Vec<AssetVersion>,
    pub next_page_token: Option<String>,
}

#[derive(Deserialize, Debug)]
#[serde(rename_all = "camelCase")]
pub struct AssetMinimal {
    pub asset_id: u64,
    // pub name: String,
}

#[derive(Deserialize, Debug)]
#[serde(rename_all = "camelCase")]
pub struct AssetsPageResponse {
    // pub prev_page_cursor: Option<String>,
    pub next_page_cursor: Option<String>,
    pub data: Vec<AssetMinimal>,
}

pub struct Client {
    http: reqwest::Client,
    api_key: String,
    ratelimits: Mutex<HashMap<String, Arc<Mutex<RatelimitBucket>>>>,
    on_ratelimit: Option<Box<dyn Fn(String, Duration) + 'static + Send + Sync>>,
}

impl Client {
    pub fn new(api_key: String) -> Self {
        let http = reqwest::Client::builder()
            .user_agent(concat!(
                env!("CARGO_PKG_NAME"),
                "/",
                env!("CARGO_PKG_VERSION")
            ))
            .build()
            .unwrap();
        Self {
            ratelimits: Mutex::new(HashMap::new()),
            http,
            api_key,
            on_ratelimit: None,
        }
    }

    /// Sets the on ratelimit callback which is passed the ratelimit key and duration of ratelimit
    pub fn on_ratelimit<F: Fn(String, Duration) + 'static + Send + Sync>(&mut self, callback: F) {
        self.on_ratelimit = Some(Box::new(callback));
    }

    /// Acquires exclusive access of the bucket for a key
    ///
    /// We use `Arc<Mutex<RatelimitBucket>>` so multiple refs can exist to the mutex of the bucket.
    /// This way each bucket is independent, but we of course still need a Mutex over all the ratelimits
    /// to ensure insertion of new buckets is safe.
    async fn ratelimit_bucket(&self, key: &str) -> OwnedMutexGuard<RatelimitBucket> {
        let mut ratelimits = self.ratelimits.lock().await;
        let bucket = ratelimits
            .entry(key.to_owned())
            .or_insert(Arc::new(Mutex::new(RatelimitBucket {
                remaining: 0,
                sent: 0,
                reset: Instant::now(),
                updated: Instant::now(),
                called_on_ratelimit: false,
            })));
        bucket.clone().lock_owned().await
    }

    /// Sends a request, parses error out and returns raw response in success case
    ///
    /// Errors docs: https://create.roblox.com/docs/cloud/reference/errors
    /// Rate limit docs: https://create.roblox.com/docs/cloud/reference/rate-limits
    async fn send_request(&self, ratelimit_key: &str, mut request: Request) -> Result<Response> {
        let method = request.method().clone();
        let url = request.url().to_string();
        // By default, query params are stripped (this is mainly for non-api URLs that expose secrets in query)
        let mut redacted_url = {
            let mut redacted = request.url().clone();
            redacted.set_query(None);
            format!("{} (redacted query) ", redacted.to_string())
        };

        // API specific handling
        if let Some(host) = request.url().host_str()
            && API_HOSTS.contains(&host)
        {
            request
                .headers_mut()
                .insert("X-API-KEY", self.api_key.parse().unwrap());
            // API does not expose secret in query
            redacted_url = url.clone();
        }

        // Keep retrying on ratelimits
        loop {
            {
                // Before requesting, check for existing ratelimit
                let mut bucket = self.ratelimit_bucket(ratelimit_key).await;
                let now = Instant::now();
                // If not enough remaining to sent another AND not reset, need to wait until reset
                if bucket.sent >= bucket.remaining && bucket.reset > now {
                    let retry_after = bucket.reset - now;
                    if retry_after.as_secs() > 1 {
                        if let Some(callback) = &self.on_ratelimit
                            && !bucket.called_on_ratelimit
                        {
                            bucket.called_on_ratelimit = true;
                            callback(ratelimit_key.to_owned(), retry_after);
                        }
                        trace!(
                            "Out of requests on {redacted_url} ({ratelimit_key}), retrying in {:.2}s to avoid ratelimit",
                            retry_after.as_secs_f64()
                        );
                    }
                    drop(bucket);

                    // Sleep and retry
                    sleep(retry_after).await;
                    trace!("Finished waiting, retrying {redacted_url} ({ratelimit_key})");

                    continue;
                }

                bucket.sent += 1;
            }

            trace!("Requesting {method} {redacted_url}");
            let req_err = |source| RequestError::Request {
                method: method.clone(),
                url: redacted_url.clone(),
                source,
            };
            let response = self
                .http
                .execute(request.try_clone().unwrap())
                .await
                .map_err(req_err)?;
            let status = response.status();

            trace!("{status} on {method} {redacted_url}");

            // Ratelimits automatically retried based on headers
            let received = Instant::now();
            let headers = response.headers();
            let remaining_header: Option<u64> = headers
                .get("x-ratelimit-remaining")
                .and_then(|value| value.to_str().ok())
                .and_then(|value| value.parse().ok());
            let reset_header: Option<u64> = headers
                .get("x-ratelimit-reset")
                .and_then(|value| value.to_str().ok())
                .or_else(|| {
                    headers
                        .get("retry-after")
                        .and_then(|value| value.to_str().ok())
                })
                .and_then(|value| value.parse().ok());

            {
                let mut bucket = self.ratelimit_bucket(ratelimit_key).await;

                // Update remaining & reset if after reset time
                if received > bucket.updated
                    && let Some(remaining) = remaining_header
                    && let Some(reset) = reset_header
                    && received >= bucket.reset
                {
                    trace!(
                        "Detected bucket reset, updating {redacted_url} ({ratelimit_key}) remaining to {remaining}"
                    );

                    // Reset sent back the amount that was used
                    bucket.sent -= bucket.remaining.min(bucket.sent);

                    // Remaining is +1 because the initial request is not counted in this
                    bucket.remaining = remaining + 1;
                    bucket.reset = received + Duration::from_secs(reset);

                    bucket.updated = received;
                    bucket.called_on_ratelimit = false;
                }

                // If we hit this status, we messed up tracking - sleep and retry
                if status == StatusCode::TOO_MANY_REQUESTS {
                    bucket.remaining = bucket.remaining.max(bucket.sent);
                    let retry_after = reset_header.unwrap_or(5);
                    bucket.reset = received + Duration::from_secs(retry_after);
                    warn!(
                        "Ratelimited on {redacted_url} ({ratelimit_key}), retrying in {retry_after}s",
                    );
                    continue;
                }
            }

            if !status.is_success() {
                let headers = response.headers().clone();
                let text = response.text().await.map_err(req_err)?;
                return Err(RequestError::Api {
                    method: method.clone(),
                    url: url.clone(),
                    status,
                    headers: headers,
                    error: serde_json::from_str(&text).map_err(|source| RequestError::Parse {
                        method: method.clone(),
                        url: redacted_url.clone(),
                        body: text.clone(),
                        source,
                    })?,
                });
            }

            return Ok(response);
        }
    }

    /// Sends a request and handles deserialization
    async fn send_request_and_deserialize<Res: DeserializeOwned>(
        &self,
        ratelimit_key: &str,
        request: Request,
    ) -> Result<Res> {
        let method = request.method().clone();
        let url = request.url().to_string();
        let response = self.send_request(ratelimit_key, request).await?;
        let text = response
            .text()
            .await
            .map_err(|source| RequestError::Request {
                method: method.clone(),
                url: url.clone(),
                source,
            })?;
        Ok(
            serde_json::from_str(&text).map_err(|source| RequestError::Parse {
                method: method.clone(),
                url: url.clone(),
                body: text.clone(),
                source,
            })?,
        )
    }

    /// Gets a specific Url and attempts to deserialize response
    pub async fn get<U: IntoUrl, Res: DeserializeOwned>(
        &self,
        ratelimit_key: &str,
        url: U,
    ) -> Result<Res> {
        self.send_request_and_deserialize(
            ratelimit_key,
            self.http.get(url).build().expect("Failed to build request"),
        )
        .await
    }

    /// Gets a specific Url, serializing body, and attempts to deserialize response
    pub async fn post<U: IntoUrl, Req: Serialize, Res: DeserializeOwned>(
        &self,
        ratelimit_key: &str,
        url: U,
        body: Req,
    ) -> Result<Res> {
        self.send_request_and_deserialize(
            ratelimit_key,
            self.http
                .post(url)
                .json(&body)
                .build()
                .expect("Failed to build request"),
        )
        .await
    }

    // Gets a specific Url, handling errors, returning the raw response if successful
    pub async fn raw_get<U: IntoUrl>(&self, ratelimit_key: &str, url: U) -> Result<Response> {
        self.send_request(
            ratelimit_key,
            self.http.get(url).build().expect("Failed to build request"),
        )
        .await
    }

    /// Returns introspection of an API key - can be used to validate if an API key is enabled and not expired
    ///
    /// Docs: https://create.roblox.com/docs/cloud/auth/api-keys#introspect-api-keys
    pub async fn introspect(&self) -> Result<IntrospectResponse> {
        self.post(
            "introspect",
            format!("{API_BASE}/api-keys/v1/introspect"),
            IntrospectRequest {
                api_key: self.api_key.clone(),
            },
        )
        .await
    }

    /// Gets a group
    ///
    ///
    /// Docs:
    pub(crate) async fn group(&self, group_id: u64) -> Result<Group> {
        self.get("group", format!("{API_BASE}/cloud/v2/groups/{group_id}"))
            .await
    }

    /// Gets the universe id for a place id
    ///
    /// Requires no authentication
    ///
    /// Undocumented (see https://devforum.roblox.com/t/httpsapisrobloxcomuniversesv1placesplaceiduniverse-endpoint-is-not-documented/4915512)
    pub async fn universe_containing_place(
        &self,
        place_id: u64,
    ) -> Result<UniverseContainingPlaceResponse> {
        self.get(
            "universe_containing_place",
            format!("{API_BASE}/universes/v1/places/{place_id}/universe"),
        )
        .await
    }

    /// Gets details for a universe
    ///
    /// Requires no authentication
    ///
    /// Docs: https://create.roblox.com/docs/en-us/cloud/reference/features/universes#Cloud_GetUniverse
    pub async fn universe(&self, universe_id: u64) -> Result<Universe> {
        self.get(
            "universe",
            format!("{API_BASE}/cloud/v2/universes/{universe_id}"),
        )
        .await
    }

    /// Gets details for a place
    ///
    /// Requires no authentication
    ///
    /// Docs: https://create.roblox.com/docs/en-us/cloud/reference/features/places#Cloud_GetPlace
    pub async fn place(&self, universe_id: u64, place_id: u64) -> Result<Place> {
        let mut url = Url::parse(&format!(
            "{API_BASE}/cloud/v2/universes/{universe_id}/places/{place_id}"
        ))
        .unwrap();
        {
            let mut query = url.query_pairs_mut();
            query.append_pair(
                "readMask",
                "description,isPublished,icon,previews,socialLink",
            );
        }
        self.get("place", url).await
    }

    /// Gets a page of versions of an place, with notes and contributor information
    ///
    /// Requires universe.place:read ON EVERYTHING (see https://devforum.roblox.com/t/getplaceversionhistory-endpoint-should-not-require-scope-to-all-resources/4976529 for feature request)
    ///
    /// Docs: https://create.roblox.com/docs/en-us/cloud/reference/domains/apis#PlaceVersion_GetPlaceVersionHistory
    pub async fn place_versions_page(
        &self,
        place_id: u64,
        next_cursor: Option<String>,
    ) -> Result<PlaceVersionsResponse> {
        let mut url = Url::parse(&format!(
            "{API_BASE}/place-version-history-api/v1/{place_id}/history"
        ))
        .unwrap();
        {
            let mut query = url.query_pairs_mut();
            query.append_pair("pageSize", "101");
            if let Some(next_cursor) = next_cursor {
                query.append_pair("cursor", &next_cursor);
            }
        }
        self.get("place_versions_page", url).await
    }

    /// Gets details for a asset
    ///
    /// Requires asset:read
    ///
    /// Docs: https://create.roblox.com/docs/en-us/cloud/reference/features/assets#Assets_GetAsset
    pub async fn asset(&self, asset_id: u64) -> Result<Asset> {
        self.get("asset", format!("{API_BASE}/assets/v1/assets/{asset_id}"))
            .await
    }

    /// Gets an asset delivery URL of an asset
    ///
    /// Requires legacy-asset:manage
    ///
    /// Docs: https://create.roblox.com/docs/en-us/cloud/reference/domains/apis#get_asset_delivery_api_v1_assetId__assetId__version__versionNumber_
    pub async fn asset_version_delivery(
        &self,
        asset_id: u64,
        version: u64,
    ) -> Result<AssetDeliveryResponse> {
        self.get(
            "asset_version_delivery",
            format!("{API_BASE}/asset-delivery-api/v1/assetId/{asset_id}/version/{version}"),
        )
        .await
    }

    /// Gets a page of versions of an asset
    ///
    /// Requires asset:read
    ///
    /// Docs: https://create.roblox.com/docs/cloud/reference/features/assets#Assets_ListAssetVersions
    pub async fn asset_versions_page(
        &self,
        asset_id: u64,
        next_page_token: Option<String>,
    ) -> Result<AssetVersionsResponse> {
        let mut url =
            Url::parse(&format!("{API_BASE}/assets/v1/assets/{asset_id}/versions")).unwrap();
        {
            let mut query = url.query_pairs_mut();
            query.append_pair("maxPageSize", "50");
            if let Some(next_page_token) = next_page_token {
                query.append_pair("pageToken", &next_page_token);
            }
        }
        self.get("asset_versions_page", url).await
    }

    /// Gets a page of assets of a certain type for a user or group
    pub async fn get_assets_page(
        &self,
        asset_type: &AssetType,
        group_id: Option<u64>,
        cursor: Option<String>,
    ) -> Result<AssetsPageResponse> {
        let mut url =
            Url::parse(&format!("{ITEMCONFIGURATION_BASE}/v1/creations/get-assets")).unwrap();
        {
            let mut query = url.query_pairs_mut();
            query.append_pair("AssetType", &asset_type.to_string());
            query.append_pair("limit", "100");
            if let Some(group_id) = group_id {
                query.append_pair("GroupId", &group_id.to_string());
            }
            if let Some(cursor) = cursor {
                query.append_pair("cursor", &cursor);
            }
        }
        self.get("get_assets_page", url).await
    }
}
