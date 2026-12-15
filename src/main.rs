use chrono::{DateTime, Utc};
use datahugger::{
    crawl,
    crawler::{CrawlerError, ProgressManager},
    resolve, resolve_doi_to_url, Entry,
};
use exn::Exn;
use futures::stream;
use futures_core::stream::BoxStream;
use futures_util::StreamExt;
use indicatif::ProgressBar;
use req_packager::{
    grpc::{
        dataplayer_service_server::DataplayerServiceServer,
        dataset_service_server::DatasetServiceServer, tool_service_server::ToolServiceServer,
    },
    rocrate_gen::{build_rocrate_from_launch_request, VreLaunchRequest},
    Artifact, DataRelayer, DataSource, Dataplayer, DatasetInfo, DatasetLocator, Dispatcher,
    FileEntry, HandlerId, LaunchError, LaunchInput, LaunchOutcome, RawToken, RenameName,
    SearchType, Slot, SlotTyp, SlotValue, SOURCE_DATAHUGGER, SOURCE_FILEDB, TaskHandler, ToolDatabase, ToolKind, ToolMeta,
    ToolSearch, ToolSource, ToolState, UserId, UserInfo,
};
use reqwest::{
    header::{HeaderMap, HeaderValue, AUTHORIZATION, USER_AGENT},
    Client, ClientBuilder,
};
use reqwest_middleware::ClientWithMiddleware;
use serde::{Deserialize, Serialize};
use serde_json::json;
use serde_json::Value as JsonValue;
use sqlx::{types::time::OffsetDateTime, PgPool};
use tonic_health::server::HealthReporter;

use tokio::sync::RwLock;
use uuid::Uuid;

use anyhow::Context;
use std::{
    collections::HashMap,
    path::PathBuf,
    str::FromStr,
    sync::{Arc, LazyLock},
    time::Duration,
};
use tonic::transport::Server;
use url::Url;

struct DatahuggerDataSource {
    pool: PgPool,
}

impl DatahuggerDataSource {
    pub async fn new(database_url: &str) -> anyhow::Result<Self> {
        let pool = PgPool::connect(database_url).await?;
        Ok(Self { pool })
    }
}

trait CrawlFileExt {
    fn crawl_file(
        self,
        client: &Client,
        mp: impl ProgressManager,
    ) -> BoxStream<'static, Result<FileEntry, Exn<CrawlerError>>>;
}

impl CrawlFileExt for datahugger::Dataset {
    fn crawl_file(
        self,
        client: &Client,
        mp: impl ProgressManager,
    ) -> BoxStream<'static, Result<FileEntry, Exn<CrawlerError>>> {
        let root_dir = self.root_dir();
        let client = ClientWithMiddleware::new(client.clone(), []);
        crawl(client, Arc::clone(&self.backend), root_dir, mp.clone())
            .filter_map(|res| async move {
                match res {
                    // TODO: need dir as well for the layout in the UI.
                    Ok(Entry::Dir(_)) => None,
                    Ok(Entry::File(f)) => {
                        let f: FileEntry = f.into();
                        Some(Ok(f))
                    }
                    Ok(Entry::Zip(_)) => None,
                    Err(e) => Some(Err(e)),
                }
            })
            .boxed()
    }
}

#[derive(Clone)]
struct NoProgress;

impl ProgressManager for NoProgress {
    fn insert(&self, _index: usize, _pb: ProgressBar) -> ProgressBar {
        ProgressBar::hidden()
    }

    fn insert_from_back(&self, _index: usize, _pb: ProgressBar) -> ProgressBar {
        ProgressBar::hidden()
    }
}

/// The `FileEntry.path` of each filedb row, given as `(file_name, download_url)`
/// pairs: the file's name, as the warehouse harvested it.
///
/// filedb stores no folder for a file (for Dataverse, `file_name` is
/// `dataFile.filename` without its `directoryLabel`), so the listing is flat.
/// Two files with the same name in different folders would then share a path,
/// and the UI would show only one of them. A name that occurs more than once
/// is therefore put under a folder named after the file's id, the last segment
/// of its download URL (`618254/data.csv`), which keeps the name itself exact.
///
/// TODO: filedb should gain a real `path` column that, like datahugger, is a
/// path relative to the dataset root, so that the filedb listing is laid out
/// exactly the same as the datahugger one.
fn filedb_file_paths(rows: &[(&str, &str)]) -> Vec<String> {
    let names: Vec<String> = rows
        .iter()
        .map(|(file_name, download_url)| filedb_file_name(file_name, download_url))
        .collect();
    let mut counts: HashMap<&str, usize> = HashMap::new();
    for name in &names {
        *counts.entry(name.as_str()).or_default() += 1;
    }
    names
        .iter()
        .zip(rows)
        .map(|(name, (_, download_url))| {
            if counts[name.as_str()] > 1 {
                format!("{}/{name}", file_name_from_download_url(download_url))
            } else {
                name.clone()
            }
        })
        .collect()
}

/// A filedb row's `file_name`. A blank one, or one that is itself a URL, falls
/// back to the last segment of `download_url`: a URL in `FileEntry.path` makes
/// the UI render a folder tree (`https:` -> host -> `api` -> ...).
fn filedb_file_name(file_name: &str, download_url: &str) -> String {
    let is_url = Url::parse(file_name.trim()).is_ok_and(|url| url.has_host());
    if file_name.trim().is_empty() || is_url {
        return file_name_from_download_url(download_url);
    }
    file_name.to_string()
}

/// The last non-empty path segment of a download URL, or the whole string when
/// it does not parse as a URL.
fn file_name_from_download_url(download_url: &str) -> String {
    let Ok(url) = Url::parse(download_url) else {
        return download_url.to_string();
    };
    let Some(mut segments) = url.path_segments() else {
        return download_url.to_string();
    };
    segments
        .rfind(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| download_url.to_string())
}

impl DatahuggerDataSource {
    /// Query filedb for a record's files by its `record_identifier` and optional
    /// `harvest_url`. Returns `None` when filedb has no row (so the caller can
    /// fall back), and an error when the database itself failed.
    async fn query_record_files(
        &self,
        record_identifier: &str,
        harvest_url: Option<&str>,
    ) -> anyhow::Result<Option<Vec<FileEntry>>> {
        #[derive(Debug, sqlx::FromRow)]
        struct RecordFile {
            file_name: String,
            download_url: String,
            file_type: Option<String>,
            file_size: Option<i64>,
            checksum_type: Option<String>,
            checksum_value: Option<String>,
            updated_at: OffsetDateTime,
        }

        let rows = match harvest_url {
            Some(harvest_url) => {
                sqlx::query_as::<_, RecordFile>(
                    r#"
                    SELECT
                        file_name,
                        download_url,
                        file_type,
                        file_size,
                        checksum_type::text AS checksum_type,
                        checksum_value,
                        updated_at
                    FROM record_files
                    WHERE record_identifier = $1 AND harvest_url = $2
                    "#,
                )
                .bind(record_identifier)
                .bind(harvest_url)
                .fetch_all(&self.pool)
                .await?
            }
            None => {
                sqlx::query_as::<_, RecordFile>(
                    r#"
                    SELECT
                        file_name,
                        download_url,
                        file_type,
                        file_size,
                        checksum_type::text AS checksum_type,
                        checksum_value,
                        updated_at
                    FROM record_files
                    WHERE record_identifier = $1
                    "#,
                )
                .bind(record_identifier)
                .fetch_all(&self.pool)
                .await?
            }
        };

        if rows.is_empty() {
            return Ok(None);
        }

        // filedb has no path column, only the file's name (see `filedb_file_paths`).
        let paths = filedb_file_paths(
            &rows
                .iter()
                .map(|r| (r.file_name.as_str(), r.download_url.as_str()))
                .collect::<Vec<_>>(),
        );
        let files: Vec<FileEntry> = rows
            .into_iter()
            .zip(paths)
            .map(|(r, path)| {
                FileEntry {
                    download_url: Some(r.download_url),
                    path,
                    is_dir: false,
                    size_bytes: r.file_size.unwrap_or(0) as u64,
                    mime_type: r.file_type,
                    checksum: r.checksum_value,
                    // XXX: should make the name consistent
                    modified_at: DateTime::<Utc>::from_timestamp(
                        r.updated_at.unix_timestamp(),
                        r.updated_at.nanosecond(),
                    )
                    .unwrap(),
                }
            })
            .collect();

        Ok(Some(files))
    }

    /// Crawl the dataset from the source through datahugger, as the last-resort
    /// fallback when filedb does not know the record.
    async fn crawl_files_by_url(&self, url: &str) -> anyhow::Result<BoxStream<'static, FileEntry>> {
        let user_agent = format!(
            "datahugger-over-eosc-coordinator/{}",
            env!("CARGO_PKG_VERSION")
        );
        let mut headers = HeaderMap::new();
        if let Ok(token) = std::env::var("GITHUB_TOKEN") {
            headers.insert(
                AUTHORIZATION,
                HeaderValue::from_str(&format!("token {token}"))?,
            );
        }
        if let Ok(token) = std::env::var("DRYAD_API_TOKEN") {
            headers.insert(
                AUTHORIZATION,
                HeaderValue::from_str(&format!("Bearer {token}"))?,
            );
        }
        headers.insert(USER_AGENT, HeaderValue::from_str(&user_agent)?);
        let client = ClientBuilder::new()
            .user_agent(user_agent)
            .default_headers(headers)
            .use_native_tls()
            .build()?;
        let mut url = url.to_string();
        if url.starts_with("https://doi.org/") {
            let doi = url.trim_start_matches("https://doi.org/");
            url = resolve_doi_to_url(&client, doi, true)
                .await
                .map_err(|e| anyhow::anyhow!("{e:?}"))?;
        }
        let mp = NoProgress;

        let ds = resolve(&url).await.expect("datahugger not able to fetch");
        let files = ds
            .crawl_file(&client, mp)
            // TODO: I need log on error cases on the server.
            .filter_map(|f| async move { f.ok() })
            .boxed();
        Ok(files)
    }
}

#[async_trait::async_trait]
impl DataSource for DatahuggerDataSource {
    async fn get_dataset_info(&self, locator: &DatasetLocator) -> anyhow::Result<DatasetInfo> {
        let url = locator.url.clone();
        let info = DatasetInfo {
            uuid: Uuid::new_v4(),
            url,
            id: "dummy".to_string(),
            description: "datahugger not yet support dataset metadata harvesting".to_string(),
            total_files: None,
            total_size_bytes: None,
            created_at: None,
            updated_at: None,
            tags: HashMap::new(),
        };
        Ok(info)
    }

    async fn list_files(&self, locator: &DatasetLocator) -> anyhow::Result<(&'static str, BoxStream<'static, FileEntry>)> {
        // 1. filedb's unique key for a record: record identifier + harvest endpoint.
        if let (Some(record_identifier), Some(harvest_url)) = (
            locator
                .record_identifier
                .as_deref()
                .filter(|s| !s.trim().is_empty()),
            locator
                .harvest_url
                .as_deref()
                .filter(|s| !s.trim().is_empty()),
        ) {
            if let Some(files) = self.query_record_files(record_identifier, Some(harvest_url)).await? {
                return Ok((SOURCE_FILEDB, stream::iter(files).boxed()));
            }
        }

        // 2. filedb keyed by the record identifier alone — for doi.org URLs that
        // is the bare DOI, otherwise the URL as sent.
        let record_key = locator
            .url
            .strip_prefix("https://doi.org/")
            .or_else(|| locator.url.strip_prefix("http://doi.org/"))
            .unwrap_or(locator.url.as_str());
        if let Some(files) = self.query_record_files(record_key, None).await? {
            return Ok((SOURCE_FILEDB, stream::iter(files).boxed()));
        }

        // 3. last resort: crawl the source through datahugger.
        Ok((SOURCE_DATAHUGGER, self.crawl_files_by_url(&locator.url).await?))
    }
}

/// init with the root_api url, must be an valid url, to the version.
/// A valid example is:
/// http://tool-registry.eosc-data-commons.dansdemo.nl/api/v1/
pub struct ToolRegistry {
    root_api: Url,
}

impl ToolRegistry {
    fn new(root_api: Url) -> Self {
        ToolRegistry { root_api }
    }
}

// This is the type for the obj get from tool registry.
// Need to map to the Slot of inner representation.
// e.g. inputs
// "inputs": [
//     {
//         "id": "input.tsv",
//         "name": "Zebrafish pectoral-fin gene list",
//         "type": [
//             "File",
//             "TextDigitalDocument"
//         ],
//         "description": "",
//         "additional_type": null,
//         "encoding_format": "text/tab-separated-values"
//     }
// ],
#[derive(Deserialize, Debug)]
struct ResponseSlot {
    id: String,
    name: String,
    #[serde(rename = "type")]
    slot_typ: Vec<String>,
    description: Option<String>,
    additional_type: Option<String>,
    encoding_format: Option<String>,
    #[serde(default)]
    optional: bool,
    // TODO: file_formats: Vec<String>,
}

impl From<ResponseSlot> for Slot {
    fn from(value: ResponseSlot) -> Self {
        let types: Vec<String> = value
            .slot_typ
            .iter()
            .map(|t| t.to_ascii_lowercase())
            .collect();

        let has = |substring: &str| types.iter().any(|t| t.contains(substring));

        let slot_typ = if has("file") {
            SlotTyp::File
        } else if has("string") {
            SlotTyp::Str
        } else if has("boolean") {
            SlotTyp::Flag
        } else if has("number") {
            SlotTyp::Num
        } else if has("formalparameter") {
            SlotTyp::FormalParameter
        } else {
            SlotTyp::Unknown
        };

        Slot {
            id: value.id,
            slot_typ,
            name: value.name,
            is_optional: value.optional,
        }
    }
}

// This is the type for handle the API call return form api/tools/{id}
#[derive(Deserialize, Debug)]
struct OneToolPinResponse {
    id: String,
    source_url: String,
    source_identifier: String,
    #[serde(rename = "title")]
    name: String,
    description: Option<String>,
    types: Vec<String>,
    version: Option<String>,
    inputs: Vec<ResponseSlot>,
    raw_metadata: JsonValue,
}

// This is the type for handle the API call return form api/search/ and api/match
// NOTE: (jyu) this should revisit to align with the ToolMetadata schema: https://github.com/EOSC-Data-Commons/toolmeta-harvester/blob/main/src/toolmeta_harvester/db/models.py
#[derive(Deserialize, Debug)]
struct OneToolSearchResponse {
    id: String,
    source_url: String,
    source_identifier: String,
    #[serde(rename = "title")]
    name: String,
    description: Option<String>,
    types: Vec<String>,
    version: Option<String>,
    inputs: Option<Vec<ResponseSlot>>,
}

impl From<OneToolSearchResponse> for ToolMeta {
    fn from(resp: OneToolSearchResponse) -> Self {
        let slots = resp
            .inputs
            .unwrap_or_default()
            .into_iter()
            .map(Into::into)
            .collect();

        let kind = if resp.types.iter().any(|t| t == "data access") {
            ToolKind::SlotsAndFiles
        } else {
            ToolKind::SlotsOnly
        };

        Self {
            id: resp.id.to_string(),
            version: resp.version.unwrap_or_default(),
            uri: resp.source_url,
            types: resp.types,
            name: resp.name,
            description: resp.description.unwrap_or_default(),
            slots,
            kind,
            raw_metadata: serde_json::Value::Null,
        }
    }
}

static TOOLS: LazyLock<Vec<ToolMeta>> = LazyLock::new(|| {
    vec![
        ToolMeta {
            id: "::st:001".to_string(),
            version: "v0.1.3".to_string(),
            name: "EOSC-Data-Commons/binder-python-tool".to_string(),
            uri: "https://github.com/EOSC-Data-Commons/binder-python-tool".to_string(),
            types: vec!["general".to_string(), "egi-replay".to_string()],
            description: "binder python tool in egi-replay".to_string(),
            slots: vec![],
            kind: ToolKind::DatasetOnly,
            raw_metadata: json!({
                "urlpath": "notebooks/python.ipynb"
            }
            ),
        },
        ToolMeta {
            id: "::st:002".to_string(),
            version: "v0".to_string(),
            name: "Reproduciple Research Platform (RRP)".to_string(),
            uri: "https://rrp-eosc.ethz.ch/".to_string(),
            types: vec!["general".to_string(), "rrp".to_string()],
            description: "RRP as genenal tool".to_string(),
            slots: vec![
                Slot {
                    id: "image_0.tif".to_string(),
                    name: "Image 0 (TIF)".to_string(),
                    slot_typ: SlotTyp::File,
                    is_optional: false,
                },
                Slot {
                    id: "image_1.tif".to_string(),
                    name: "Image 1 (TIF)".to_string(),
                    slot_typ: SlotTyp::File,
                    is_optional: false,
                },
            ],
            kind: ToolKind::DatasetOnly,
            raw_metadata: json!({
                "repositoryUrl": "https://gitlab.ethz.ch/Reproducible-Research-Platform/tools/Cell-Doubling-Time",
                "docker_image": "reproducibleresearchplatform/rrp-eosc:cell-doubling-time_1.0.1"
            }),
        },
        ToolMeta {
            id: "::st:003".to_string(),
            version: "v0".to_string(),
            name: "CernBox".to_string(),
            uri: "cernbox.cern.ch".to_string(),
            types: vec!["data access".to_string(), "cernbox".to_string()],
            description: "Tool to send files to CernBox user".to_string(),
            slots: vec![Slot {
                id: "shared_with".to_string(),
                name: "Shared With".to_string(),
                slot_typ: SlotTyp::Str,
                is_optional: false,
            }],
            kind: ToolKind::SlotsAndFiles,
            raw_metadata: json!({}),
        },
    ]
});

#[async_trait::async_trait]
impl ToolSource for ToolRegistry {
    async fn search_tools_by_text(&self, text: &str) -> anyhow::Result<Vec<ToolMeta>> {
        let url = format!("{}/tools/search?q={}&limit=6", self.root_api.as_str(), text);
        tracing::debug!("search_tools_by_text url: {}", url);

        let response = reqwest::get(&url).await?;

        tracing::debug!("search_tools_by_text status: {}", response.status());

        let body = response.text().await?;

        tracing::debug!("search_tools_by_text raw response: {}", body);

        let resp: Vec<OneToolSearchResponse> = serde_json::from_str(&body)?;
        let tools: Vec<ToolMeta> = resp.into_iter().map(Into::into).collect();

        Ok(tools)
    }

    async fn find_tools(&self, search: ToolSearch<'_>) -> anyhow::Result<Vec<ToolMeta>> {
        let client = reqwest::Client::new();


        #[derive(Serialize, Debug)]
        #[serde(tag = "type")]
        enum Payload {
            #[serde(rename = "semantic")]
            Semantic { query: String, limit: usize },
            #[serde(rename = "dataset")]
            Description { description: String, limit: usize },
        }

        let ToolSearch {
            query,
            limit,
            search_type,
        } = search;

        let payload = match search_type {
            SearchType::Semantic => Payload::Semantic {
                query: query.to_string(),
                limit,
            },
            SearchType::Description => Payload::Description {
                description: query.to_string(),
                limit,
            },
        };

        tracing::debug!("posting match payload {}", serde_json::to_string(&payload)?);

        let url = format!("{}/tools/match", self.root_api.as_str());

        let response: Vec<OneToolSearchResponse> = client
            .post(url)
            .header("Accept", "application/json")
            .header("Content-Type", "application/json")
            .json(&payload)
            .send()
            .await?
            .json()
            .await?;

        let tools: Vec<ToolMeta> = response.into_iter().map(|resp| resp.into()).collect();

        // let mut tools = Vec::with_capacity(response.len());
        //
        // for result in response {
        //     tools.push(self.get_tool(&result.id.to_string()).await?);
        // }

        Ok(tools)
    }

    async fn get_tool(&self, id: &str) -> anyhow::Result<ToolMeta> {
        let tool_url = format!("{}/tools/{}", self.root_api.as_str(), id);

        tracing::info!("get_tool tool_url: {}", tool_url);
        let tool_resp = reqwest::get(&tool_url)
            .await
            .context("failed requesting tool")?
            .error_for_status()
            .context("failed fetching tool")?;

        tracing::info!("get_tool tool status: {}", tool_resp.status());

        let tool_body = tool_resp
            .text()
            .await
            .context("failed reading tool response body")?;

        tracing::debug!("get_tool raw tool response: {}", tool_body);

        let mut resp: OneToolPinResponse = serde_json::from_str(&tool_body)
            .with_context(|| format!("failed deserializing tool response for id {}", id))?;

        let slots = resp.inputs.into_iter().map(Into::into).collect::<Vec<_>>();

        let kind = if resp.types.iter().any(|t| t == "data access") {
            ToolKind::SlotsAndFiles
        } else {
            ToolKind::SlotsOnly
        };

        Ok(ToolMeta {
            id: id.to_string(),
            version: resp.version.unwrap_or_default(),
            uri: resp.source_url,
            types: resp.types,
            name: resp.name,
            description: resp.description.unwrap_or_default(),
            slots,
            kind,
            raw_metadata: resp.raw_metadata,
        })
    }
}

struct MockDispatcher {
    db: RwLock<HashMap<Uuid, TaskHandler>>,
}

impl MockDispatcher {
    fn new() -> Self {
        Self {
            db: RwLock::new(HashMap::new()),
        }
    }
}

#[async_trait::async_trait]
impl Dispatcher for MockDispatcher {
    // // launch a vre with the launch request, return the callback url when it is ready
    async fn launch(
        &self,
        user_info: &UserInfo,
        token: &RawToken,
        tool: &ToolMeta,
        input: &LaunchInput,
        api_keys: &HashMap<String, String>,
    ) -> anyhow::Result<LaunchOutcome> {
        // it also relates to the auth problem, who has the access to the vre? who should control
        // the permission of vre. I think it should be the vre provider and somewhere there is a
        // mapping for what eosc user can access which vres. Should this all kept in an auth server
        // (assume it will be one), or dispatcher maintain the table and mapping??
        // thus non-mock one should take care of auth here or somewhere in front

        // in the mock, this will be just
        // 1. have a in-memory db (mocked by HashMap) to record user and tools launched
        // 2. return a dummy url to be printed in the UI frontend.

        // should tool meta contain all info to let dispatcher know "how to launch a tool?"

        // VIP
        // RRP
        //

        // XXX: mock only the galaxy behavior, @reggie we need to find the pattern here to do the proper
        // abstraction.
        //
        // POST https://usegalaxy.eu/api/workflow_landings
        // ```json
        // {
        //   "public": false,
        //   "workflow_id": "https://dockstore.org/api/ga4gh/trs/v2/tools/%23workflow%2Fgithub.com%2Flaitanawe%2Fismb2024%2Fgalaxy_example/versions/main/PLAIN_GALAXY/descriptor/Galaxy-Workflow-reverse_file_galaxy_workflow.ga", # trs is one of the ga4gh spec, defind the API, of it is a workflow or tool.
        //   "workflow_target_type": "trs_url", # trs standard
        //   "request_state": {
        //     "simpletext_input": {
        //       "class": "File",
        //       "filetype": "txt",
        //       "location": "https://example-files.online-convert.com/document/txt/example.txt"
        //     }
        //   }
        // }
        // ```
        // HTTP 200
        // [Asserts]
        // jsonpath "$.uuid" exists
        // [Captures]
        // landing_uuid: jsonpath "$.uuid"
        //
        // return this url
        // # GET https://usegalaxy.eu/workflow_landings/{{landing_uuid}}?public=false

        // NOTE: @reggie, I want ToolMeta include info says "I am a tool need to use galaxy as VRE
        // to launch me. Then in the realworld `launch` implementation it goes to dispatcher to
        // launch the galaxy with the specific information attached."
        //
        // struct ToolMeta {
        //     // id, version, name, description, slots are needed by the UI.
        //     id: String,
        //     version: String,
        //     name: String,
        //     description: String,
        //
        //     // XXX: !!! runtime is a VRE type which indicate how the tool need to be launched.
        //     // not very clear how the VRE specific information passed to here, because different
        //     // VRE has different information required, therefore the layout of input is dynamic.
        //     // `workflow_id` and `trs_url` are such kinds of information.
        //
        //     runtime: RuntimeMeta,
        // }
        //
        // struct RuntimeMeta {
        //     kind: RuntimeKind, // this not dynamically support adding new runtime
        //     config: serde_json::Value,
        // }
        //
        // enum RuntimeKind {
        //     Galaxy,
        //     RRP,
        //     VIP,
        // }
        //
        // fun foo(tool: ToolMeta) {
        //      match tool.runtime.kind {
        //          RuntimeKind::Galaxy {
        //              let cfg: GalaxyRuntime = serde_json::from_value(runtime.config)?;
        //              ...
        //          }
        //      }
        // }
        //
        // // json will be like
        // // {
        // //   "id": "toolid-706",
        // //   "runtime": {
        // //     "config": {
        // //       "workflow_id": "xxx",
        // //       "workflow_target_type": "trs_url",
        // //       "request_state": {
        // //         "simpletext_input": {
        // //           "class": "File",
        // //           "filetype": "txt",
        // //           "location": "https://example-files.online-convert.com/document/txt/example.txt"
        // //         }
        // //       }
        // //     }
        // //   }
        // // }
        //
        // proxy/plugin runs for every VRE in its own process and talk to dispatcher with a well
        // defined protocol.

        // TODO: tool slots type need to be validated here before send the final launch action.
        // This can also happens in the frontend to prevent user pass the wrong type.
        // libmagic (its ML support version) can be used to do file type validation beyond the
        // extension.

        // NOTE: the actual logic here should be:
        // 1. check the tool type, if it is a) from workflowhub and b) galaxy tool
        // 2. get the workflowhub ga4ph link.
        // 3. assemble the payload
        // 4. send the payload
        //
        // NOTE: There are two variable approaches:
        // 1. tool meta contains only the vre id, the vre payload in assemble by the specific
        //    service.
        // 2. tool meta contains runtime type (id to identify the vre again), but contain the
        //    config with known layout for VREs.
        //
        // jyu: approach (1) is more proper in production, but require dispatcher / or another
        // component play the role as "VRE" registry.
        //
        #[derive(Deserialize)]
        struct VersionResp {
            id: String,
            name: String,
        }

        let uid = &user_info.sub;

        // let is_vip =
        //     tool.types.contains(&"boutique".to_string()) && tool.types.contains(&"vip".to_string());
        // let is_cernbox = tool.types.contains(&"cernbox".to_string());
        // let is_oscar = tool.types.contains(&"oscar".to_string());
        // let is_galaxy = tool.types.contains(&"galaxy_workflow".to_string())
        //     && tool.types.contains(&"workflowhub".to_string());

        // Use the cesnet dispatcher (ro-crate) for these VRE types instead of the
        // local mocked dispatch.
        if !tool.types.contains(&"rrp".to_string()) {
            // create the ro_crate
            let task_id = uuid::Uuid::new_v4();

            let user_agent = format!(
                "eosc-coordinator-through-dispatcher/{}",
                env!("CARGO_PKG_VERSION")
            );
            let client = ClientBuilder::new()
                .user_agent(user_agent)
                .use_native_tls()
                .build()?;

            #[derive(Deserialize)]
            struct TaskResponse {
                task_id: String,
            }

            let req = VreLaunchRequest {
                tool: tool.clone(),
                input: input.clone(),
                runtime_platform: None,
            };

            let rocrate = build_rocrate_from_launch_request(&req)?;

            // Carry the generated RO-Crate alongside every failure below, so the
            // matchmaker UI can offer the user a download of the exact crate that
            // the dispatcher rejected.
            let with_rocrate = |message: String| -> anyhow::Error {
                anyhow::Error::new(LaunchError {
                    message,
                    rocrate: Some(rocrate.clone()),
                })
            };

            tracing::debug!("{}", serde_json::to_string_pretty(&rocrate).unwrap());

            let response = client
                .post("https://dev2.player.eosc-data-commons.eu/requests/metadata_rocrate/")
                .bearer_auth(token)
                .json(&rocrate)
                .send()
                .await
                .map_err(|e| with_rocrate(format!("failed to send launch request to dispatcher: {e}")))?
                .error_for_status()
                .map_err(|e| with_rocrate(format!("dispatcher rejected the launch request: {e}")))?;

            let task: TaskResponse = response
                .json()
                .await
                .map_err(|e| with_rocrate(format!("failed to parse dispatcher response: {e}")))?;

            // Mirrors the dispatcher's `public_record` contract:
            // {task_id, status, stage?, result?, error?}.
            // `result` is the free-form value the task stored (the launched artifact
            // on SUCCESS, e.g. {"url": "..."}); `error` is why it failed.
            #[derive(Debug, Deserialize)]
            struct TaskStatus {
                task_id: String,
                status: String,
                #[serde(default)]
                stage: Option<String>,
                #[serde(default)]
                result: Option<JsonValue>,
                #[serde(default)]
                error: Option<String>,
            }

            impl TaskStatus {
                /// The launched VRE's callback url, when the task produced one.
                fn callback_url(&self) -> Option<&str> {
                    self.result.as_ref()?.get("url")?.as_str()
                }
            }

            let dispatcher_task_id = task.task_id;
            tracing::debug!("task_id {}", dispatcher_task_id);

            let mut attempts = 0;
            loop {
                let task_status: TaskStatus = client
                    .get(format!(
                        "https://dev2.player.eosc-data-commons.eu/requests/{dispatcher_task_id}"
                    ))
                    .bearer_auth(token)
                    .send()
                    .await
                    .map_err(|e| with_rocrate(format!("failed to poll dispatcher status: {e}")))?
                    .error_for_status()
                    .map_err(|e| with_rocrate(format!("dispatcher status poll returned error: {e}")))?
                    .json()
                    .await
                    .map_err(|e| with_rocrate(format!("failed to parse dispatcher status: {e}")))?;

                tracing::info!(
                    "task_state id: {}, state: {}",
                    task_status.task_id,
                    task_status.status
                );

                tracing::debug!("{}", task_status.task_id);
                tracing::debug!("{}", task_status.status);

                // PENDING 20 times
                // Every pending sleep 2 secs, the total time out is 40 secs.
                if attempts >= 20 {
                    return Err(with_rocrate(
                        "Project did not reach 'Ready' status after 20 attempts".to_string(),
                    ));
                }
                attempts += 1;
                let st = task_status.status.as_str();
                tracing::debug!("state: {}", st);

                match st {
                    "SUCCESS" => {
                        let callback = Url::from_str(
                            task_status.callback_url().ok_or_else(|| {
                                with_rocrate(format!(
                                    "dispatcher reported SUCCESS without a callback url: {:?}",
                                    task_status.result
                                ))
                            })?,
                        )
                        .map_err(|e| {
                            with_rocrate(format!(
                                "dispatcher returned an invalid callback url {:?}: {e}",
                                task_status.callback_url()
                            ))
                        })?;

                        let artifact = Artifact::HostedTool { callback };
                        let task_handler = TaskHandler {
                            id: HandlerId(task_id),
                            user_id: UserId(uid.to_string()),
                            state: ToolState::Ready,
                            artifact,
                        };

                        // XXX (jyu): this should be taken care by dispatcher, here has zero
                        // information on what VRE it is.
                        let mut db = self.db.write().await;
                        db.entry(task_id).or_insert(task_handler);

                        return Ok(LaunchOutcome {
                            task_id,
                            rocrate: Some(rocrate.clone()),
                        });
                    }
                    "FAILURE" | "DESTROYED" => {
                        let reason = task_status
                            .error
                            .as_deref()
                            .unwrap_or("dispatcher reported no reason");
                        return Err(with_rocrate(format!("Task failed: {reason}")));
                    }
                    "PENDING" | "PROGRESS" => {
                        if let Some(stage) = &task_status.stage {
                            tracing::debug!("task {} stage: {}", task_status.task_id, stage);
                        }
                        tokio::time::sleep(Duration::from_secs(2)).await;
                        continue;
                    }
                    status => {
                        return Err(with_rocrate(format!("Unknown status: {status}")));
                    }
                }
            }
        }
        else
        // RRP go through mocked dispatcher traffic
        {
            let task_id = uuid::Uuid::new_v4();
            let backend_url = "https://rrp-eosc.ethz.ch";
            let client = Client::builder().build()?;

            // let LaunchInput::FilesOnly(files) = input else {
            //     panic!("not possible.")
            // };
            let hdataset = &input.dataset;
            let doi = hdataset.url.trim_start_matches("https://doi.org/");
            // dbg!(doi);
            // doi = "10.5281/zenodo.20507550"

            // CREATE PROJECT
            let slots = &input.slots;

            // Build per-file mounts from the UI's slot->file mapping. When none
            // are provided, fall back to mounting the whole dataset (no `path`),
            // so RRP downloads the entire Zenodo record.
            let file_mounts: Vec<serde_json::Value> = slots
                .iter()
                .filter_map(|(key, entry)| {
                    let slot = tool.slots.iter().find(|s| s.name == *key)?;

                    match entry {
                        SlotValue::File(f) => {
                            let path = &f.path.trim_start_matches("__ROOT__/");

                            Some(serde_json::json!({
                                "mountPath": slot.id,
                                "source": {
                                    "type": "zenodo",
                                    "doi": doi
                                },
                                "path": path
                            }))
                        }
                        _ => None, // ignore non-files
                    }
                })
                .collect();

            let mount_whole_dataset = file_mounts.is_empty();

            let data_mounts = if mount_whole_dataset {
                vec![serde_json::json!({
                    "mountPath": "data",
                    "source": {
                        "type": "zenodo",
                        "doi": doi
                    }
                })]
            } else {
                file_mounts
            };

            let image = tool
                .raw_metadata
                .get("docker_image")
                .and_then(|v| v.as_str())
                .expect("didn't find urlpath");

            // FIXME: the image should coming from tool-metadata
            let project_data = serde_json::json!({
                "image": image,
                "name": format!("eosc: '{}'", hdataset.title),
                "description": hdataset.description,
                "resources": {
                    "cpu": 1.0,
                    "memMb": 2048
                },
                "dataMounts": data_mounts,
            });

            // // FIXME: start project and pass files into it
            // let Ok(oidc_agent_token) = std::env::var("OIDC_AGENT_TOKEN") else {
            //     panic!("oidc_agent_token not found in env var")
            // };
            let resp = client
                .post(format!("{}/external/dispatcher/v1/projects", backend_url))
                .bearer_auth(token)
                .json(&project_data)
                .send()
                .await?;

            if !resp.status().is_success() {
                dbg!("fail here");
                let artifact = Artifact::FailedTool;
                // TODO: use TaskHandler::new()
                let task_handler = TaskHandler {
                    id: HandlerId(task_id),
                    user_id: UserId(uid.to_string()),
                    state: ToolState::Exception,
                    artifact,
                };

                let mut db = self.db.write().await;
                db.entry(task_id).or_insert(task_handler);

                return Ok(LaunchOutcome {
                    task_id,
                    rocrate: None,
                });
            }

            let location = resp
                .headers()
                .get("Location")
                .and_then(|v| v.to_str().ok())
                .map(|s| s.to_string());

            // NOTE: a rust excersize, why this moves??
            // let location = resp.headers().get("Location").and_then(|v| v.to_str().ok());

            tracing::info!("Create project: {}", resp.status());

            // Poll and wait until creationStatus == "Ready"
            let project_url = resp.json::<serde_json::Value>().await?["id"]
                .as_str()
                .expect("missing project id")
                .to_string();

            let mut attempts = 0;
            loop {
                if attempts >= 20 {
                    return Err(anyhow::anyhow!(
                        "Project did not reach 'Ready' status after 20 attempts"
                    ));
                }

                attempts += 1;

                let status_resp = client.get(&project_url).bearer_auth(token).send().await?;

                let json: serde_json::Value = status_resp.json().await?;
                let status = json["creationStatus"].as_str().unwrap_or("");

                if status == "Ready" {
                    break;
                }

                tokio::time::sleep(Duration::from_secs(2)).await;

                tracing::info!("Poll and wait creation: attempts {}", attempts);
            }

            let repository_url = tool
                .raw_metadata
                .get("repositoryUrl")
                .and_then(|v| v.as_str())
                .expect("didn't find urlpath");

            // Clone repository (async)
            let clone_resp = client
                .post(format!("{}/clone", project_url))
                .bearer_auth(token)
                .json(&serde_json::json!({
                    "repositoryUrl": repository_url
                }))
                .send()
                .await?;

            let clone_json: serde_json::Value = clone_resp.json().await?;

            // Poll clone execution until "Success"
            let execution_url = clone_json["execution"]
                .as_str()
                .expect("missing execution url")
                .to_string();

            let mut attempts = 0;
            loop {
                if attempts >= 20 {
                    return Err(anyhow::anyhow!(
                        "Project did not reach 'Ready' status after 20 attempts"
                    ));
                }

                attempts += 1;

                let resp = client.get(&execution_url).bearer_auth(token).send().await?;

                let json: serde_json::Value = resp.json().await?;
                let status = json["status"].as_str().unwrap_or("");

                if status == "Success" {
                    break;
                }

                tokio::time::sleep(Duration::from_secs(2)).await;

                tracing::info!("Poll and wait execution: attempts {}", attempts);
            }

            // Checkout branch (blocking)
            client
                .post(format!("{}/checkout", project_url))
                .bearer_auth(token)
                .json(&serde_json::json!({
                    "ref": "main"
                }))
                .send()
                .await?
                .error_for_status()?;

            // Trigger data retrival
            client
                .post(format!("{}/data", project_url))
                .bearer_auth(token)
                .send()
                .await?
                .error_for_status()?;

            // poll and wait for
            let mut attempts = 0;
            loop {
                if attempts >= 20 {
                    return Err(anyhow::anyhow!(
                        "Project (file staging) did not reach 'Ready' status after 20 attempts"
                    ));
                }
                attempts += 1;

                let resp = client.get(&project_url).bearer_auth(token).send().await?;

                let json: serde_json::Value = resp.json().await?;

                let is_staged = if mount_whole_dataset {
                    json["dataStatus"]["data"]["status"]
                        .as_str()
                        .unwrap_or("") == "Available"
                } else {
                    slots.iter().all(|(key, _)| {
                        let slot = tool
                            .slots
                            .iter()
                            .find(|&s| s.name == *key)
                            // TODO: (jyu) This should be an error to tool developer (and who
                            // registered the tool), not to user. (But user can report to tool provider).
                            .expect("slot id should align between tool meta and input");
                        json["dataStatus"][&slot.id]["status"]
                            .as_str()
                            .unwrap_or("") == "Available"
                    })
                };

                if is_staged {
                    break;
                }

                tokio::time::sleep(Duration::from_secs(2)).await;

                tracing::info!("Poll and wait datastaging: attempts {}", attempts);
            }

            // return the callback url

            let project_code = location
                .and_then(|loc| loc.split('/').next_back().map(|s| s.to_owned()))
                .expect("project id not there");

            tracing::info!("Project code: {}", project_code);

            let callback_url = Url::from_str(&format!("{}/projects/{}", backend_url, project_code))
                .expect("valid url");
            tracing::info!("Callback URL: {}", callback_url);

            // XXX: get status should be moved to monitor_state.
            // the state monitor is a dummy one that directly send Ready signal.
            // It should be send a stream with updating states.

            ///// -----------
            let artifact = Artifact::HostedTool {
                callback: callback_url,
            };
            // TODO: use TaskHandler::new()
            let task_handler = TaskHandler {
                id: HandlerId(task_id),
                user_id: UserId(uid.to_string()),
                state: ToolState::Ready,
                artifact,
            };

            let mut db = self.db.write().await;
            db.entry(task_id).or_insert(task_handler);

            Ok(LaunchOutcome {
                task_id,
                rocrate: None,
            })
        } 
    }

    async fn get_artifact(&self, handler_id: &Uuid) -> anyhow::Result<Artifact> {
        let db = self.db.read().await;
        let hd = db.get(handler_id).unwrap();
        let artifact = hd.artifact.clone();
        Ok(artifact)
    }

    async fn query_tasks(&self, uid: &str) -> anyhow::Result<Vec<TaskHandler>> {
        let db = self.db.read().await;
        let out = db
            .values()
            .filter(|th| th.user_id.0 == uid)
            .cloned()
            .collect::<Vec<_>>();
        Ok(out)
    }

    async fn get_state(&self, task_uuid: &Uuid) -> anyhow::Result<ToolState> {
        let db = self.db.read().await;
        let hd = db.get(task_uuid).unwrap();
        let status = hd.state.clone();
        Ok(status)
    }
}

async fn report_service_status(reporter: HealthReporter) {
    // TODO: the real report should report all sub-services by making health check to the source
    loop {
        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
        reporter
            .set_serving::<DataplayerServiceServer<Dataplayer>>()
            .await;
    }
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let (health_report, health_service) = tonic_health::server::health_reporter();
    health_report
        .set_serving::<DatasetServiceServer<Dataplayer>>()
        .await;
    health_report
        .set_serving::<ToolServiceServer<ToolDatabase>>()
        .await;
    health_report
        .set_serving::<DataplayerServiceServer<Dataplayer>>()
        .await;
    tokio::spawn(report_service_status(health_report.clone()));

    tracing_subscriber::fmt()
        .with_env_filter("info") // filter logs by level
        .init();

    let addr = "0.0.0.0:50051".parse()?;
    // XXX: when new type/tool added, do I want to reload the packager in the memory?
    // pro: tool/type-registry is more static and they usually don't have many updates, query is faster
    // (however there is not too much query needed, just index visiting).
    // con: the packager need to be initialized, how freq it happens to take latest list?
    //
    let db_url = format!(
        "postgresql://{}:{}@{}:{}/{}",
        std::env::var("POSTGRES_USER").unwrap_or("postgres".to_string()),
        std::env::var("POSTGRES_PASSWORD").unwrap_or("test".to_string()),
        std::env::var("POSTGRES_ADDRESS").unwrap_or("localhost".to_string()),
        std::env::var("POSTGRES_PORT").unwrap_or("5432".to_string()),
        std::env::var("FILE_DB").unwrap_or("filedb".to_string()),
    );
    let data_src = DatahuggerDataSource::new(&db_url).await?;
    let data_src = Arc::new(data_src);

    let data_relayer = DataRelayer::new(data_src);

    // NOTE: Use dans API only for the development phase, it will convert to using API deployed at
    // cyfronet in the tagged releases.
    //
    let tool_registry_api = std::env::var("TOOL_REGISTRY_API")
    	.unwrap_or("https://tool-registry-api.eosc-data-commons.dansdemo.nl/api/v1".to_string());

    let root_api = Url::from_str(&tool_registry_api).expect("invalid url");
    let tool_src = Arc::new(ToolRegistry::new(root_api));
    let tool_src_cloned = Arc::clone(&tool_src);
    let tool_srv = ToolDatabase::new(tool_src_cloned);

    let dispatcher = Arc::new(MockDispatcher::new());
    let tool_src_cloned = Arc::clone(&tool_src);
    let data_player = Dataplayer::new(dispatcher, tool_src_cloned);

    Server::builder()
        .add_service(health_service)
        .add_service(DatasetServiceServer::new(data_relayer))
        .add_service(ToolServiceServer::new(tool_srv))
        .add_service(DataplayerServiceServer::new(data_player))
        .serve(addr)
        .await?;
    Ok(())
}
