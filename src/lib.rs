pub mod grpc {
    include!("./generated/coordinator.v1.rs");
}

pub mod rocrate_gen;

use chrono::{DateTime, TimeZone, Utc};
use datahugger::FileMeta;
use futures_util::StreamExt;
use jsonwebtoken::dangerous::insecure_decode;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value as JsonValue};

use futures_core::stream::BoxStream;
use grpc::{
    browse_dataset_response::{BrowsePhase, Event},
    browse_error::ErrorCode,
    dataset_service_server::DatasetService,
    BrowseComplete, BrowseDatasetRequest, BrowseDatasetResponse, BrowseError, BrowseProgress,
};

use prost_types::Timestamp;
use std::{
    collections::HashMap,
    path::PathBuf,
    str::FromStr,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc,
    },
    time::{SystemTime, UNIX_EPOCH},
};
use tokio::sync::mpsc;
use tokio_stream::wrappers::ReceiverStream;
use tonic::{Request, Response, Status};
use url::Url;
use uuid::Uuid;

use crate::grpc::{
    dataplayer_service_server::DataplayerService, get_artifact_response::EntryPoint,
    tool_service_server::ToolService, tool_state, BrowseDatasetByUrlRequest, BrowseToolsRequest,
    BrowseToolsResponse, DropRequest, DropResponse, GetArtifactRequest, GetArtifactResponse,
    GetStateRequest, GetStateResponse, GetToolRequest, LaunchToolRequest, LaunchToolResponse,
    MatchToolsByDescriptionRequest, MatchToolsByDescriptionResponse, MatchToolsByRecordRequest,
    MonitorStateRequest, MonitorStateResponse, QueryUserRequest, QueryUserResponse,
    SearchToolsByTextRequest, SearchToolsByTextResponse, ToolResponse, ToolTaskHandler,
};

fn current_timestamp() -> Timestamp {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("Time went backwards");
    Timestamp {
        seconds: now.as_secs().cast_signed(),
        nanos: now.subsec_nanos().cast_signed(),
    }
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct DatasetInfo {
    pub uuid: Uuid,
    pub url: String,
    pub id: String,
    pub description: String,
    pub total_files: Option<u64>,
    pub total_size_bytes: Option<u64>,
    pub created_at: Option<DateTime<Utc>>,
    pub updated_at: Option<DateTime<Utc>>,
    pub tags: HashMap<String, String>,
}

impl From<DatasetInfo> for grpc::DatasetInfo {
    fn from(d: DatasetInfo) -> Self {
        let created_at = d.created_at.map(|t| Timestamp {
            seconds: t.timestamp(),
            nanos: 0,
        });
        let updated_at = d.updated_at.map(|t| Timestamp {
            seconds: t.timestamp(),
            nanos: 0,
        });
        grpc::DatasetInfo {
            url_datarepo: d.url,
            id_dataset: d.id,
            description: d.description,
            total_files: d.total_files,
            total_size_bytes: d.total_size_bytes,
            created_at,
            updated_at,
            tags: d.tags,
        }
    }
}

#[async_trait::async_trait]
pub trait DataSource: Send + Sync + 'static {
    // get dataset information
    async fn get_dataset_info(&self, uuid: &str) -> anyhow::Result<DatasetInfo>;
    /// list files in the dataset
    /// # Errors
    /// ???
    async fn list_files(&self, uuid: &str) -> anyhow::Result<BoxStream<'static, FileEntry>>;
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct FileEntry {
    pub download_url: Option<String>,
    pub path: String,
    pub is_dir: bool,
    pub size_bytes: u64,
    pub mime_type: Option<String>,
    pub checksum: Option<String>,
    pub modified_at: DateTime<Utc>,
}

impl From<FileMeta> for FileEntry {
    fn from(meta: FileMeta) -> Self {
        FileEntry {
            download_url: Some(meta.download_url().to_string()),
            path: meta.path().to_string(),
            // XXX: for some dataset, this can be a folder
            is_dir: false,
            // XXX: how to deal the case when size is unknown from datahugger?
            size_bytes: meta.size().unwrap_or(0),
            mime_type: meta.mimetype().map(|m| format!("{m}")),
            checksum: None,
            // XXX: modified time??
            modified_at: DateTime::from_timestamp_nanos(323),
        }
    }
}

impl From<FileEntry> for grpc::FileEntry {
    fn from(f: FileEntry) -> Self {
        let modified_at = Timestamp {
            seconds: f.modified_at.timestamp(),
            nanos: 0,
        };
        grpc::FileEntry {
            download_url: f.download_url,
            path: f.path,
            is_dir: f.is_dir,
            size_bytes: f.size_bytes,
            mime_type: f.mime_type,
            checksum: f.checksum,
            checksum_type: None, // TODO: ?
            modified_at: Some(modified_at),
        }
    }
}

impl From<grpc::FileEntry> for FileEntry {
    fn from(value: grpc::FileEntry) -> Self {
        let modified_at = value
            .modified_at
            .map(|ts| Utc.timestamp_opt(ts.seconds, ts.nanos as u32).unwrap())
            .unwrap_or(Utc.timestamp_opt(0, 0).unwrap());

        FileEntry {
            download_url: value.download_url,
            path: value.path,
            is_dir: value.is_dir,
            size_bytes: value.size_bytes,
            mime_type: value.mime_type,
            checksum: value.checksum,
            modified_at,
        }
    }
}

#[derive(Debug)]
struct Dataset {
    // XXX: I don't want to couple the grpc logic with business logic, so I need real type for both
    // datasetinfo and fileentry.
    info: DatasetInfo,
    files: Vec<FileEntry>,
}

// TODO: rename to DataRepositoryProxy??
// This play the role to relay the API calls to source data repository through filemetrix service.
pub struct DataRelayer {
    // TODO: source of tool-registry, mocked by a JSON, in production can be just tool-registry
    // API call address.
    // TODO: source of type-registry, mocked by a JSON
    // TODO: source of data repositories, mocked by a sqlite, the arch here not clear, should this
    // all behind the filemetrix? Or get from filemetrix (seems better because I don't want RP
    // tangled directly with DB, it is good to have operations behind filemetrix and this is one of
    // the roles filemetrix need to play) the basic info and query from DB after?
    data_source: Arc<dyn DataSource>,
}

impl DataRelayer {
    pub fn new(src: Arc<dyn DataSource>) -> Self {
        Self { data_source: src }
    }
}

// XXX: the logic and transport mixed here, I need to have a DatasetBrowser for the inner browse
// logic, then I can do the same no matter for filemetrix, or self directy service, or mocked test.
#[allow(clippy::too_many_lines)]
#[tonic::async_trait]
impl DatasetService for DataRelayer {
    type BrowseDatasetStream = ReceiverStream<Result<BrowseDatasetResponse, Status>>;
    type BrowseDatasetByUrlStream = ReceiverStream<Result<BrowseDatasetResponse, Status>>;

    async fn browse_dataset_by_url(
        &self,
        request: Request<BrowseDatasetByUrlRequest>,
    ) -> Result<Response<Self::BrowseDatasetByUrlStream>, Status> {
        // tracing::info!("Got a request to browser dataset: {request:?}");
        let (tx, rx) = mpsc::channel(16);
        let data_source = Arc::clone(&self.data_source);

        // XXX: didn't take care of the cancellation when error raise. (do I keep on sending files
        // on I abort and cancel the whole rpc call?) Is the database file metadata fetch give all
        // files in one call, or it also give files one by one? (The DB might just give everything
        // in one call, and the error is handled by DB itself.)
        tokio::spawn(async move {
            // INIT Phase
            let req = request.get_ref();
            let url = &req.url;

            // TODO:
            // NOTE: datasets are with versions
            // while files are with modified/updated timestamps.
            let dataset_info = match data_source.get_dataset_info(url).await {
                Ok(info) => info,
                Err(err) => {
                    let err = BrowseError {
                        code: ErrorCode::UnavailableFilemetrix as i32,
                        message: format!("unable to get dataset info of url: {url}, because of filemetrix error: {err}"),
                        path: None,
                        fatal: true,
                    };
                    tx.send(Ok(BrowseDatasetResponse {
                        phase: BrowsePhase::PhaseInit as i32,
                        event: Some(Event::Error(err)),
                    }))
                    .await
                    .ok();

                    return;
                }
            };
            tx.send(Ok(BrowseDatasetResponse {
                phase: BrowsePhase::PhaseInit as i32,
                event: Some(Event::DatasetInfo(dataset_info.clone().into())),
            }))
            .await
            .ok();

            tx.send(Ok(BrowseDatasetResponse {
                phase: BrowsePhase::PhaseBrowsing as i32,
                event: Some(Event::Progress(BrowseProgress {
                    files_scanned: 0,
                    bytes_scanned: 0,
                    percent: 0,
                    path: None,
                })),
            }))
            .await
            .ok();

            // Browsing, keep on sending file info of the dataset asynchronously
            // NOTE: here it assume list_files return a stream, this assumption comes from
            // datahugger functionality. For DB might better use another mechanism.
            let files = match data_source.list_files(url).await {
                Ok(files) => files,
                Err(err) => {
                    tracing::error!("cannot resolve files from url: {url}");
                    let err = BrowseError {
                        code: ErrorCode::UnavailableFilemetrix as i32,
                        message: format!(
                            "unable to list files from url: {url}, because of filemetrix error: {err}"
                        ),
                        path: None,
                        fatal: true,
                    };
                    tx.send(Ok(BrowseDatasetResponse {
                        phase: BrowsePhase::PhaseInit as i32,
                        event: Some(Event::Error(err)),
                    }))
                    .await
                    .ok();

                    return;
                }
            };

            let files_count = Arc::new(AtomicU64::new(0));
            let bytes_count = Arc::new(AtomicU64::new(0));
            // TODO: I may want to have pagination to at most showing 100 entries by default.
            // I need then have sever wait for incomming message to continue, bilateral required
            // and input needs to be a stream.
            files.for_each_concurrent(10, |file| {
                // dbg!(files_count);
                let tx = tx.clone();
                let dataset_info = dataset_info.clone();
                let files_count = files_count.clone();
                let bytes_count = bytes_count.clone();
                async move {
                    let filepath = file.path.clone();
                    let sizebytes = file.size_bytes;
                    if let Err(err) = tx
                        .send(Ok(BrowseDatasetResponse {
                            phase: BrowsePhase::PhaseBrowsing as i32,
                            event: Some(Event::FileEntry(file.clone().into())),
                        }))
                        .await
                    {
                        // Err
                        let err = BrowseError {
                            code: ErrorCode::UnavailableFile as i32,
                            message: format!("unable to send file: {url} file: {filepath} to client, because of: {err}"),
                            path: None,
                            fatal: true,
                        };
                        tx.send(Ok(BrowseDatasetResponse {
                            phase: BrowsePhase::PhaseInit as i32,
                            event: Some(Event::Error(err)),
                        }))
                        .await
                        .ok();
                    } else {
                        // Ok
                        let (new_files, new_bytes) = if !file.is_dir {
                            let new_files = files_count.fetch_add(1, Ordering::Relaxed) + 1;

                            let new_bytes =
                                bytes_count.fetch_add(sizebytes, Ordering::Relaxed)
                                + sizebytes;
                            (new_files, new_bytes)
                        } else {
                            (0,0)
                        };
                        let percent = match dataset_info.total_files {
                            Some(nfiles) => ((new_files as f64 / nfiles as f64) * 100.0) as u32,
                            None => 1,
                        };
                        tx.send(Ok(BrowseDatasetResponse {
                            phase: BrowsePhase::PhaseBrowsing as i32,
                            event: Some(Event::Progress(BrowseProgress {
                                files_scanned: new_files,
                                bytes_scanned: new_bytes,
                                // FIXME: don't calculate percent in server side, because the
                                // respond arrive in client side without orders.
                                // let the client compute the progress.
                                #[allow(clippy::cast_possible_truncation)]
                                percent,
                                path: None,
                        })),
                        }))
                        .await
                        .ok();
                    };

                    // TODO: further operations include:
                    // 1. file download, provide here? yes and calling scanning for mime-type and
                    //    checksum automatically if the file is small (this rely on the file size must
                    //    know beforehead).
                    // 3. mime type deduct?? should this purely be the responsibility of filemetrix??
                    //    (yes here)
                    // 2. relay file to the VREs? in a separated step? (in the seprated step)
                }
            }).await;

            let files_count = files_count.load(Ordering::Relaxed);
            let bytes_count = bytes_count.load(Ordering::Relaxed);
            let success = files_count == dataset_info.clone().total_files.unwrap_or(1)
                && bytes_count == dataset_info.clone().total_size_bytes.unwrap_or(1);

            tx.send(Ok(BrowseDatasetResponse {
                phase: BrowsePhase::PhaseCompleted as i32,
                event: Some(Event::Complete(BrowseComplete {
                    total_files: files_count,
                    total_size_bytes: bytes_count,
                    success,
                    finish_at: Some(current_timestamp()),
                })),
            }))
            .await
            .ok();
        });

        Ok(Response::new(ReceiverStream::new(rx)))
    }

    /// browse dataset through filemetrix API calls.
    /// XXX: I am expecting more than what filemetrix can provide.
    /// I mock those functionalities here and request filemetrix to have thoes implemneted.
    /// I need a service to downlead files for quick assessing (like a caching, caching <100k files).
    async fn browse_dataset(
        &self,
        request: Request<BrowseDatasetRequest>,
    ) -> Result<Response<Self::BrowseDatasetStream>, Status> {
        // TODO: tracing
        // tracing::info!("Got a request to browser dataset: {request:?}");
        let (tx, rx) = mpsc::channel(16);
        let data_source = Arc::clone(&self.data_source);

        tokio::spawn(async move {
            // INIT Phase
            let req = request.get_ref();
            let uuid = &req.uuid;
            let url_datarepo = &req.url_datarepo;
            let id = &req.id_dataset;

            // TODO:
            // NOTE: datasets are with versions
            // while files are with modified/updated timestamps.
            let dataset_info = match data_source.get_dataset_info(uuid).await {
                Ok(info) => info,
                Err(err) => {
                    let err = BrowseError {
                        code: ErrorCode::UnavailableFilemetrix as i32,
                        message: format!("unable to get dataset info of url: {url_datarepo} - id: {id}, because of filemetrix error: {err}"),
                        path: None,
                        fatal: true,
                    };
                    tx.send(Ok(BrowseDatasetResponse {
                        phase: BrowsePhase::PhaseInit as i32,
                        event: Some(Event::Error(err)),
                    }))
                    .await
                    .ok();

                    return;
                }
            };
            tx.send(Ok(BrowseDatasetResponse {
                phase: BrowsePhase::PhaseInit as i32,
                event: Some(Event::DatasetInfo(dataset_info.clone().into())),
            }))
            .await
            .ok();

            tx.send(Ok(BrowseDatasetResponse {
                phase: BrowsePhase::PhaseBrowsing as i32,
                event: Some(Event::Progress(BrowseProgress {
                    files_scanned: 0,
                    bytes_scanned: 0,
                    percent: 0,
                    path: None,
                })),
            }))
            .await
            .ok();

            // Browsing, keep on sending file info of the dataset asynchronously
            let files = match data_source.list_files(uuid).await {
                Ok(files) => files,
                Err(err) => {
                    let err = BrowseError {
                        code: ErrorCode::UnavailableFilemetrix as i32,
                        message: format!("unable to list files url: {url_datarepo} - id: {id}, because of filemetrix error: {err}"),
                        path: None,
                        fatal: true,
                    };
                    tx.send(Ok(BrowseDatasetResponse {
                        phase: BrowsePhase::PhaseInit as i32,
                        event: Some(Event::Error(err)),
                    }))
                    .await
                    .ok();

                    return;
                }
            };

            let files_count = Arc::new(AtomicU64::new(0));
            let bytes_count = Arc::new(AtomicU64::new(0));
            // TODO: I may want to have pagination to at most showing 100 entries by default.
            // I need then have sever wait for incomming message to continue, bilateral required
            // and input needs to be a stream.
            files.for_each_concurrent(10, |file| {
                // dbg!(files_count);
                let tx = tx.clone();
                let dataset_info = dataset_info.clone();
                let files_count = files_count.clone();
                let bytes_count = bytes_count.clone();
                async move {
                    let filepath = file.path.clone();
                    let sizebytes = file.size_bytes;
                    if let Err(err) = tx
                        .send(Ok(BrowseDatasetResponse {
                            phase: BrowsePhase::PhaseBrowsing as i32,
                            event: Some(Event::FileEntry(file.clone().into())),
                        }))
                        .await
                    {
                        // Err
                        let err = BrowseError {
                            code: ErrorCode::UnavailableFile as i32,
                            message: format!("unable to send file: {url_datarepo} - id: {id} - file: {filepath} to client, because of: {err}"),
                            path: None,
                            fatal: true,
                        };
                        tx.send(Ok(BrowseDatasetResponse {
                            phase: BrowsePhase::PhaseInit as i32,
                            event: Some(Event::Error(err)),
                        }))
                        .await
                        .ok();
                    } else {
                        // Ok
                        let (new_files, new_bytes) = if !file.is_dir {
                            let new_files = files_count.fetch_add(1, Ordering::Relaxed) + 1;

                            let new_bytes =
                                bytes_count.fetch_add(sizebytes, Ordering::Relaxed)
                                + sizebytes;
                            (new_files, new_bytes)
                        } else {
                            (0,0)
                        };
                        tx.send(Ok(BrowseDatasetResponse {
                            phase: BrowsePhase::PhaseBrowsing as i32,
                            event: Some(Event::Progress(BrowseProgress {
                                files_scanned: new_files,
                                bytes_scanned: new_bytes,
                                // FIXME: don't calculate percent in server side, because the
                                // respond arrive in client side without orders.
                                #[allow(clippy::cast_possible_truncation)]
                                percent: ((new_files as f64
                                    / dataset_info.total_files.unwrap() as f64) * 100.0) as u32,
                                path: None,
                        })),
                        }))
                        .await
                        .ok();
                    };

                    // TODO: further operations include:
                    // 1. file download, provide here? yes and calling scanning for mime-type and
                    //    checksum automatically if the file is small (this rely on the file size must
                    //    know beforehead).
                    // 3. mime type deduct?? should this purely be the responsibility of filemetrix??
                    //    (yes here)
                    // 2. relay file to the VREs? in a separated step? (in the seprated step)
                }
            }).await;

            let files_count = files_count.load(Ordering::Relaxed);
            let bytes_count = bytes_count.load(Ordering::Relaxed);
            // FIXME: unwrap_or default is made up
            let success = files_count == dataset_info.clone().total_files.unwrap_or(1)
                && bytes_count == dataset_info.clone().total_size_bytes.unwrap_or(1);

            tx.send(Ok(BrowseDatasetResponse {
                phase: BrowsePhase::PhaseCompleted as i32,
                event: Some(Event::Complete(BrowseComplete {
                    total_files: files_count,
                    total_size_bytes: bytes_count,
                    success,
                    finish_at: Some(current_timestamp()),
                })),
            }))
            .await
            .ok();
        });

        Ok(Response::new(ReceiverStream::new(rx)))
    }
}

#[async_trait::async_trait]
pub trait ToolRegistryClient: Send + Sync + 'static {
    // get tool info by id
    async fn get_tool(&self, id: &str) -> anyhow::Result<VirtualResearchEnv>;
    // list tools in the registry, fine to return a Vec store in the ram can handle 10,000 entries.
    async fn list_tools(&self) -> anyhow::Result<Vec<VirtualResearchEnv>>;
}

// this is supposed to be the ro-crate that contain all information to launch the vre with required
// data pointers, so dispatcher or vre (depends on design of the dispatcher) can access the data
// without the needs to store data in the middleware.
// TODO: should not use tonic's FileEntry but a businiss faced own data structure.
pub struct LaunchRequset {
    // blob: Type
    id_vre: String,
    files: Vec<FileEntry>,
}

pub struct InfoRequest {}

#[async_trait::async_trait]
pub trait DispatcherClient: Send + Sync + 'static {
    // list all vre requests and their status
    async fn check_user_requests(&self, id_user: String) -> anyhow::Result<Vec<InfoRequest>>;
    // launch a vre with the launch request, return the callback url when it is ready
    async fn launch(&self, p: LaunchRequset) -> anyhow::Result<Url>;
}

pub struct RequestPackager {
    pub tool_registry: Arc<dyn ToolRegistryClient>,
    pub dispacher: Arc<dyn DispatcherClient>,
}

// assemble service happens after user select which vre to use and what files to attach with vre.
// The recommendation is happened before this service.
// Therefore, the request contains vre id selected and file entries selected.
// As return, it response the result that client side can use to directly open the tool.
// The response is *not* streamed back but a single solide resp contains the information on how to
// redirect to the launched (or directly launch for the inline tool case) vre.
//
// For vres that need to be launched through dispatcher, the request is blocking until the vre is
// ready. We use grpc so other rpc calls are not blocked.
// #[tonic::async_trait]
// impl AssembleService for RequestPackager {
//     // XXX: this rpc call may need to be separated into two calls, one use streams to get all
//     // information needed include resources whose necessity depends on the type of tools.
//     // Then send a whole pack and return resp after launch the vre.
//     async fn package_assemble(
//         &self,
//         mut request: Request<PackageAssembleRequest>,
//     ) -> Result<Response<PackageAssembleResponse>, Status> {
//         println!("Got a request: {request:?}");
//         let tool_registry = Arc::clone(&self.tool_registry);
//         let dispacher = Arc::clone(&self.dispacher);
//
//         // client (by user) says which tool to use and which files are selected to launch with vre
//         let req = request.get_mut();
//         let id_vre = &req.id_vre;
//         let files = &mut req.file_entries;
//
//         let tool = tool_registry.get_tool(id_vre).await.map_err(|e| {
//             // convert anyhow error to tonic status
//             println!("Failed to get tool from registry: {e:?}");
//             Status::internal(format!("Failed to get tool from registry: {e}"))
//         })?;
//
//         // TODO: assemble an ro-crate and send to dispatcher and get back the required vre callback
//         match tool {
//             VirtualResearchEnv::EoscInline { id, version } => {
//                 // check file number and simply relay (because I use same data structure for the
//                 // tool registry api call) the entry to the client
//
//                 // Inline tool only support passing one file, there might be use cases the tool
//                 // processes multiple files, but impl that when the case comes.
//                 if files.len() != 1 {
//                     let err_msg = format!(
//                         "inline tool only processes on one file, get: {}",
//                         files.len()
//                     );
//                     // TODO: proper tracing log
//                     println!("{err_msg}");
//                     return Err(Status::internal(err_msg));
//                 }
//
//                 // TODO: impl From trait to do the conversion
//                 // XXX: how inline tool get the file entry information? through payload? through
//                 // url query? or other machenism??
//                 let file = files.remove(0); // pop the file entry since I don't need it anymore
//
//                 // attach the file entry info and send back to client
//                 let vre = EntryPoint::EoscInline(VreEoscInline {
//                     url_callback: "https://example.com".to_string(),
//                     file_entry: Some(file),
//                 });
//                 let vre_entry = VreEntry {
//                     id_vre: id,
//                     version,
//                     entry_point: Some(vre),
//                 };
//
//                 // vre that not through dispatcher.
//                 let resp = PackageAssembleResponse {
//                     vre_entry: Some(vre_entry),
//                 };
//                 Ok(Response::new(resp))
//             }
//             VirtualResearchEnv::Hosted {
//                 id,
//                 version,
//                 requirements,
//             } => {
//                 // assamble a package and send to dispatcher that return a callback url
//                 // TODO: can check if the quota reached, users should not allowed to launch
//                 // infinit amount of vres (avoiding ddos).
//
//                 let filenames = files
//                     .iter()
//                     .map(|f| {
//                         let p = PathBuf::from(f.path.clone());
//                         // FIXME: dontpanic
//                         let p = p.file_name().and_then(|n| n.to_str()).unwrap().to_string();
//                         p
//                     })
//                     .collect::<Vec<String>>();
//
//                 if !requirements.iter().any(|r| filenames.contains(r)) {
//                     let err_msg = format!("{requirements:?} not fullfilled",);
//                     // TODO: proper tracing log
//                     println!("{err_msg}");
//                     return Err(Status::internal(err_msg));
//                 }
//
//                 // talk to dispatcher to launch a vre
//                 let launch_req = LaunchRequset {
//                     id_vre: id.clone(),
//                     files: files.clone(),
//                 };
//                 let url_callback = dispacher.launch(launch_req).await.map_err(|e| {
//                     // convert anyhow error to tonic status
//                     Status::internal(format!("dispacher launch failed because of {e}"))
//                 })?;
//                 let url_callback = url_callback.to_string();
//
//                 let vre = EntryPoint::Hosted(VreHosted { url_callback });
//                 let vre_entry = VreEntry {
//                     id_vre: id.clone(),
//                     version,
//                     entry_point: Some(vre),
//                 };
//
//                 // vre that not through dispatcher.
//                 let resp = PackageAssembleResponse {
//                     vre_entry: Some(vre_entry),
//                 };
//                 Ok(Response::new(resp))
//             }
//             _ => unimplemented!(),
//         }
//     }
// }
//

pub enum SearchType {
    Semantic,
    Description,
}

pub struct ToolSearch<'a> {
    pub query: &'a str,
    pub limit: usize,
    pub search_type: SearchType,
}

#[async_trait::async_trait]
pub trait ToolSource: Send + Sync + 'static {
    async fn search_tools_by_text(&self, text: &str) -> anyhow::Result<Vec<ToolMeta>>;
    // async fn find_tools(&self, files: &[FileEntry]) -> anyhow::Result<Vec<ToolMeta>>;
    async fn find_tools(&self, search: ToolSearch<'_>) -> anyhow::Result<Vec<ToolMeta>>;
    async fn get_tool(&self, id: &str) -> anyhow::Result<ToolMeta>;
}

/// Harvested records of the metadata warehouse (datasetdb), for matching tools on a record's
/// description when the caller only has the record's key.
#[async_trait::async_trait]
pub trait RecordSource: Send + Sync + 'static {
    /// The `descriptions` of the record's DataCite JSON (`Value::Null` when it has none), or `None`
    /// when there is no record with this harvest URL and identifier.
    async fn record_descriptions(
        &self,
        harvest_url: &str,
        record_identifier: &str,
    ) -> anyhow::Result<Option<JsonValue>>;
}

/// Upper bound on the description sent for matching: every match is an LLM call in the tool
/// registry.
pub const MAX_MATCH_TEXT_CHARS: usize = 4000;

/// The text tools are matched on: the English description, else the first one (the same pick as
/// the `description` of a search API hit), as plain text of at most `MAX_MATCH_TEXT_CHARS`
/// characters. `None` when there is no description to match on.
pub fn description_for_matching(descriptions: &JsonValue) -> Option<String> {
    fn text_of(item: &JsonValue) -> Option<&str> {
        item.get("description").and_then(JsonValue::as_str)
    }

    let items = descriptions.as_array()?;
    let chosen = match items
        .iter()
        .find(|item| item.get("lang").and_then(JsonValue::as_str) == Some("en"))
    {
        Some(english) => text_of(english),
        None => items.first().and_then(text_of),
    }?;

    let text = strip_html(chosen)
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    if text.is_empty() {
        return None;
    }
    Some(text.chars().take(MAX_MATCH_TEXT_CHARS).collect())
}

/// Removes HTML tags and decodes the common entities, as the frontend's `stripHtml` does for the
/// descriptions it shows. A `<` that does not open a tag (as in "p < 0.05") is kept.
fn strip_html(html: &str) -> String {
    let mut text = String::with_capacity(html.len());
    let mut chars = html.chars().peekable();
    while let Some(c) = chars.next() {
        let opens_tag = c == '<'
            && chars
                .peek()
                .is_some_and(|next| next.is_ascii_alphabetic() || *next == '/' || *next == '!');
        if !opens_tag {
            text.push(c);
            continue;
        }
        let mut tag = String::from(c);
        let mut closed = false;
        for t in chars.by_ref() {
            tag.push(t);
            if t == '>' {
                closed = true;
                break;
            }
        }
        // A tag separates words ("a<br>b"); an unclosed one was not a tag after all.
        text.push_str(if closed { " " } else { &tag });
    }

    // `&amp;` last, so that "&amp;lt;" becomes "&lt;" and not "<"
    [
        ("&nbsp;", " "),
        ("&lt;", "<"),
        ("&gt;", ">"),
        ("&quot;", "\""),
        ("&#39;", "'"),
        ("&apos;", "'"),
        ("&amp;", "&"),
    ]
    .iter()
    .fold(text, |text, (entity, decoded)| {
        text.replace(entity, decoded)
    })
}

pub struct ToolDatabase {
    tool_source: Arc<dyn ToolSource>,
    record_source: Arc<dyn RecordSource>,
}

impl ToolDatabase {
    pub fn new(tool_source: Arc<dyn ToolSource>, record_source: Arc<dyn RecordSource>) -> Self {
        Self {
            tool_source,
            record_source,
        }
    }

    /// Tools for a dataset description, from the tool registry's dataset match.
    async fn match_description(&self, text: &str) -> Result<Vec<grpc::ToolMeta>, Status> {
        let tools = self
            .tool_source
            .find_tools(ToolSearch {
                query: text,
                limit: 6,
                search_type: SearchType::Description,
            })
            .await
            .map_err(|err| Status::internal(err.to_string()))?;
        Ok(tools.into_iter().map(Into::into).collect())
    }
}

#[tonic::async_trait]
impl ToolService for ToolDatabase {
    type BrowseToolsStream = ReceiverStream<Result<BrowseToolsResponse, Status>>;

    async fn get_tool(
        &self,
        request: Request<GetToolRequest>,
    ) -> Result<Response<ToolResponse>, Status> {
        let req = request.get_ref();
        let tool = self
            .tool_source
            .get_tool(&req.id)
            .await
            // retry or report mechenism.
            .map_err(|err| Status::not_found(format!("not find tool, get_tool, {err}")))?;
        Ok(Response::new(ToolResponse {
            tool: Some(tool.into()),
        }))
    }

    async fn match_tools_by_semantic(
        &self,
        req: Request<SearchToolsByTextRequest>,
    ) -> Result<Response<SearchToolsByTextResponse>, Status> {
        tracing::debug!("Got a request to match tools: {req:?}");
        let req = req.get_ref();
        let text = &req.text;

        let tools = self
            .tool_source
            .find_tools(ToolSearch {
                query: text,
                limit: 6,
                search_type: SearchType::Semantic,
            })
            .await
            .unwrap_or(Vec::new());
        tracing::debug!("tools: {:?}", tools);
        let tools = tools
            .into_iter()
            .map(|t| t.into())
            .collect::<Vec<grpc::ToolMeta>>();

        Ok(Response::new(SearchToolsByTextResponse { tools }))
    }

    async fn match_tools_by_description(
        &self,
        req: Request<MatchToolsByDescriptionRequest>,
    ) -> Result<Response<MatchToolsByDescriptionResponse>, Status> {
        tracing::debug!("Got a request to match tools: {req:?}");
        let tools = self.match_description(&req.get_ref().text).await?;
        Ok(Response::new(MatchToolsByDescriptionResponse { tools }))
    }

    async fn match_tools_by_record(
        &self,
        req: Request<MatchToolsByRecordRequest>,
    ) -> Result<Response<MatchToolsByDescriptionResponse>, Status> {
        tracing::debug!("Got a request to match tools for a record: {req:?}");
        let req = req.get_ref();
        let harvest_url = req.harvest_url.trim();
        let record_identifier = req.record_identifier.trim();
        if harvest_url.is_empty() || record_identifier.is_empty() {
            return Err(Status::invalid_argument(
                "harvest_url and record_identifier are required",
            ));
        }

        let descriptions = self
            .record_source
            .record_descriptions(harvest_url, record_identifier)
            .await
            .map_err(|err| {
                // The details (host, database, role) stay in the log, not in the response.
                tracing::error!(
                    "reading record {record_identifier} of {harvest_url} failed: {err:#}"
                );
                Status::unavailable("could not read the record from datasetdb")
            })?
            .ok_or_else(|| Status::not_found("no record with this harvest URL and identifier"))?;

        // A record without a description has nothing to match on.
        let Some(text) = description_for_matching(&descriptions) else {
            return Ok(Response::new(MatchToolsByDescriptionResponse {
                tools: vec![],
            }));
        };
        let tools = self.match_description(&text).await?;
        Ok(Response::new(MatchToolsByDescriptionResponse { tools }))
    }

    async fn search_tools_by_text(
        &self,
        req: Request<SearchToolsByTextRequest>,
    ) -> Result<Response<SearchToolsByTextResponse>, Status> {
        // tracing::info!("Got a request to search tools by req: {:?}", req);
        let req = req.get_ref();
        let text = &req.text;

        let tools = self
            .tool_source
            .search_tools_by_text(text)
            .await
            .map_err(|err| {
                Status::not_found(format!("not find tool, search_tools_by_text, {err}"))
            })?;
        tracing::debug!("tools: {:?}", tools);
        let tools = tools
            .into_iter()
            .map(|t| t.into())
            .collect::<Vec<grpc::ToolMeta>>();
        Ok(Response::new(SearchToolsByTextResponse { tools }))
    }

    // TODO: not very useful? if so deprecate it.
    async fn browse_tools(
        &self,
        request: Request<BrowseToolsRequest>,
    ) -> Result<Response<Self::BrowseToolsStream>, Status> {
        todo!()
    }
}

#[derive(Debug, Clone)]
pub enum ToolState {
    Preparing,
    Ready,
    Dropped,
    Exception,
}

impl From<ToolState> for grpc::ToolState {
    fn from(status: ToolState) -> Self {
        match status {
            ToolState::Ready => grpc::ToolState {
                log: "ready".to_string(),
                state: tool_state::State::Ready.into(),
            },
            ToolState::Preparing => grpc::ToolState {
                log: "preparing".to_string(),
                state: tool_state::State::Preparing.into(),
            },
            ToolState::Exception => grpc::ToolState {
                log: "exception".to_string(),
                state: tool_state::State::Exception.into(),
            },
            ToolState::Dropped => grpc::ToolState {
                log: "preparing".to_string(),
                state: tool_state::State::Preparing.into(),
            },
        }
    }
}

impl From<grpc::ToolState> for ToolState {
    fn from(status: grpc::ToolState) -> Self {
        match status.state() {
            tool_state::State::Preparing => ToolState::Preparing,
            tool_state::State::Ready => ToolState::Ready,
            tool_state::State::Dropped => ToolState::Dropped,
            tool_state::State::Exception => ToolState::Exception,
        }
    }
}

#[derive(Debug, Clone)]
pub struct RuntimeMeta {
    kind: RuntimeKind,
    config: serde_json::Value,
}

#[derive(Debug, Clone)]
pub enum RuntimeKind {
    Galaxy,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum SlotTyp {
    #[serde(rename = "float")]
    Num,
    #[serde(rename = "bool")]
    Flag,
    #[serde(rename = "string")]
    Str,
    #[serde(rename = "file")]
    File,
    #[serde(rename = "formal_parameter")]
    FormalParameter,
    #[serde(rename = "unknown")]
    Unknown,
}

// XXX: @reggie where do we need to make the slot type validated?
// There are following places slot type is passed.
// - type infos cleaned in tool-registry.
// - returned from tool-registry response, can be "data_input", "file", "data_collection"...
// - Here in the coordinator.
// - In the matchmaker, it should showing different input text box for different types.
// At the moment, I relay the string to UI.
// TODO: (jyu) name -> display_name
// TODO: (jyu) use enum slot_type, num/str/flag/text/file
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Slot {
    pub id: String,
    pub name: String,
    pub slot_typ: SlotTyp,
    pub is_optional: bool,
    // TODO: file_formats: Vec<String>,
}

impl From<Slot> for grpc::Slot {
    fn from(value: Slot) -> Self {
        let typ = match value.slot_typ {
            SlotTyp::Num => "number",
            SlotTyp::Flag => "flag",
            SlotTyp::Str => "string",
            SlotTyp::File => "file",
            SlotTyp::FormalParameter => "string",
            SlotTyp::Unknown => "string",
        };
        grpc::Slot {
            id: value.id,
            name: value.name,
            typ: typ.to_string(),
            is_optional: value.is_optional,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum ToolKind {
    DatasetOnly,
    SlotsOnly,
    FilesOnly,
    SlotsAndFiles,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolMeta {
    /// Id of EOSC tool, which is the id in the tool registry
    pub id: String,
    pub version: String,
    pub name: String,
    pub uri: String,
    pub types: Vec<String>,
    pub description: String,
    pub slots: Vec<Slot>,
    pub kind: ToolKind,
    // pub runtime: RuntimeMeta,
    pub raw_metadata: JsonValue,
}

impl From<ToolMeta> for grpc::ToolMeta {
    fn from(value: ToolMeta) -> Self {
        // XXX: this contains less info than the logic ToolMeta
        // If this is correct, rename it and maybe just pass an tool-id is enough??
        let kind = match value.kind {
            ToolKind::DatasetOnly => grpc::tool_meta::ToolKind::DatasetOnly,
            ToolKind::SlotsOnly => grpc::tool_meta::ToolKind::SlotsOnly,
            ToolKind::FilesOnly => grpc::tool_meta::ToolKind::FilesOnly,
            ToolKind::SlotsAndFiles => grpc::tool_meta::ToolKind::SlotsAndFiles,
        };

        grpc::ToolMeta {
            id: value.id,
            version: value.version,
            name: value.name,
            description: value.description,
            slots: value.slots.into_iter().map(|s| s.into()).collect(),
            kind: kind.into(),
        }
    }
}

#[derive(Debug, Clone)]
pub struct UserId(pub String);

impl From<UserId> for grpc::UserId {
    fn from(value: UserId) -> Self {
        grpc::UserId { inner: value.0 }
    }
}

#[derive(Debug, Clone)]
pub struct TaskHandler {
    pub id: HandlerId,
    pub user_id: UserId,
    pub state: ToolState,
    pub artifact: Artifact,
}

#[derive(Debug, Clone)]
pub struct HandlerId(pub Uuid);

impl From<HandlerId> for grpc::HandlerId {
    fn from(value: HandlerId) -> Self {
        grpc::HandlerId {
            inner: value.0.to_string(),
        }
    }
}

impl From<TaskHandler> for ToolTaskHandler {
    fn from(value: TaskHandler) -> Self {
        ToolTaskHandler {
            id: Some(value.id.into()),
            state: Some(value.state.into()),
            owner: Some(value.user_id.into()),
        }
    }
}

#[derive(Debug)]
pub struct Value {
    inner: serde_json::Value,
}

impl Value {
    pub fn get_inner(&self) -> serde_json::Value {
        self.inner.clone()
    }
}

// impl From<grpc::TypedValue> for Value {
//     fn from(value: grpc::TypedValue) -> Self {
//         match value.kind {
//             Some(kind) => match kind {
//                 grpc::typed_value::Kind::StringValue(v) => Self {
//                     inner: serde_json::Value::String(v),
//                 },
//                 grpc::typed_value::Kind::NumberValue(v) => Self {
//                     inner: serde_json::Number::from_f64(v)
//                         .map(serde_json::Value::Number)
//                         .expect("Invalid float for JSON (NaN or Infinity)"),
//                 },
//                 grpc::typed_value::Kind::BoolValue(v) => Self {
//                     inner: serde_json::Value::Bool(v),
//                 },
//                 grpc::typed_value::Kind::File(file_entry) => todo!(),
//             },
//             None => panic!("TypedValue.kind is None"),
//         }
//     }
// }

pub struct AuthToken(String);

pub type SlotName = String;
pub type RenameName = String;

#[derive(Serialize, Deserialize, Clone, Debug)]
pub enum SlotValue {
    Value(serde_json::Value),
    File(FileEntry),
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct DatasetHandle {
    pub url: String,
    pub title: String,
    pub description: String,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct LaunchInput {
    pub dataset: DatasetHandle,
    pub slots: HashMap<SlotName, SlotValue>,
    pub files: HashMap<RenameName, FileEntry>, // TODO: (jyu) this seems redundant
}

// TODO: (jyu) use more expressive types instead of String.
pub struct UserInfo {
    pub sub: String,
    pub email: String,
    pub name: String,
    pub preferred_username: String,
}

// TODO: (jyu) is name and preferred_username fully optional? Should I always fallback to email?
impl From<grpc::UserInfo> for UserInfo {
    fn from(value: grpc::UserInfo) -> Self {
        UserInfo {
            sub: value.sub,
            email: value.email,
            name: value.name.unwrap_or("<unset>".to_string()),
            preferred_username: value.preferred_username.unwrap_or("<unset>".to_string()),
        }
    }
}

pub type RawToken = String;

/// Error returned when a VRE launch fails after the RO-Crate was already built.
///
/// Carries the exact RO-Crate payload so downstream components (matchmaker) can
/// hand it back to the user for inspection/download instead of only a bare error
/// string. Implementations of [`Dispatcher`] attach this to their `anyhow` error
/// whenever they have a crate to report; consumers recover it with
/// `anyhow::Error::downcast_ref::<LaunchError>()`.
#[derive(Debug, Clone)]
pub struct LaunchError {
    pub message: String,
    pub rocrate: Option<serde_json::Value>,
}

impl std::fmt::Display for LaunchError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.message)
    }
}

impl std::error::Error for LaunchError {}

/// Marker placed between the human-readable message and the embedded RO-Crate
/// JSON inside the gRPC status message, so the matchmaker can reliably split the
/// two. Kept in sync with `extractRocrateFromError` in the matchmaker.
const ROCRATE_MARKER: &str = "\n\n---RO-CRATE-BEGIN---\n";

/// Convert an `anyhow` launch error into a `tonic::Status`. If the error carries a
/// [`LaunchError`] with a RO-Crate, the crate JSON is appended to the status
/// message after [`ROCRATE_MARKER`].
fn launch_error_to_status(err: anyhow::Error) -> Status {
    let mut message = err.to_string();

    if let Some(launch_err) = err.downcast_ref::<LaunchError>() {
        if let Some(rocrate) = &launch_err.rocrate {
            if let Ok(json) = serde_json::to_string(rocrate) {
                message.push_str(ROCRATE_MARKER);
                message.push_str(&json);
            }
        }
    }

    Status::internal(message)
}

#[async_trait::async_trait]
pub trait Dispatcher: Send + Sync + 'static {
    // TODO: for all types involved in the inner traits, should use mirror type of grpc type
    // because these traits are meant to be impl from lib, not from looking at gencode from
    // protobuf. Same for ToolService etc.
    async fn launch(
        &self,
        user_info: &UserInfo,
        token: &RawToken,
        tool: &ToolMeta,
        input: &LaunchInput,
        api_keys: &HashMap<String, String>,
    ) -> anyhow::Result<Uuid>;
    async fn get_artifact(&self, handler_id: &Uuid) -> anyhow::Result<Artifact>;
    /// get status of a tool from its handler id.
    async fn get_state(&self, handler_id: &Uuid) -> anyhow::Result<ToolState>;
    async fn query_tasks(&self, uid: &str) -> anyhow::Result<Vec<TaskHandler>>;
}

// NOTE: the flexibility of this abstraction is that I can have the persistency in dispatcher
// Or there is option that the db persistency is a table decoupled from dispatcher.
// I can have a "user states table" to record it if want to keep dispatcher very thin.
pub struct Dataplayer {
    dispatcher: Arc<dyn Dispatcher>,
    tool_source: Arc<dyn ToolSource>,
}

impl Dataplayer {
    pub fn new(dp: Arc<dyn Dispatcher>, tool_src: Arc<dyn ToolSource>) -> Self {
        Self {
            dispatcher: dp,
            tool_source: tool_src,
        }
    }
}

/// Artifact is the collection of information that user (matchmaker) can use to launch the tool
#[derive(Debug, Clone)]
pub enum Artifact {
    HostedTool { callback: Url },
    EoscInlineTool { callback: Url },
    FailedTool,
}

fn get_token_and_claims_from_request<T>(req: &Request<T>) -> Result<(String, Claims), Status> {
    // TODO: (jyu) it might be not good just return Claims, but make extral call to get
    // profile/email etc, if possible.
    let auth_header = req
        .metadata()
        .get("authorization")
        .ok_or(Status::unauthenticated("Missing authorization header"))?;

    let auth_str = auth_header
        .to_str()
        .map_err(|_| Status::unauthenticated("Invalid authorization header"))?;

    if !auth_str.starts_with("Bearer ") {
        return Err(Status::unauthenticated("Expected Bearer token"));
    }

    let token = &auth_str[7..]; // strip "Bearer "

    // Decode JWT
    // NOTE: no need because coordinator is only accessable from inside cyfronet.
    let token_data =
        insecure_decode::<Claims>(token).map_err(|_| Status::unauthenticated("Invalid token"))?;

    // let secret = std::env::var("OIDC_CLIENT_SECRET").unwrap();
    // let decoding_key = DecodingKey::from_secret(secret.as_bytes()); // or public key if RS256
    // let token_data = decode::<Claims>(token, &decoding_key, &Validation::new(Algorithm::HS256))
    //     .map_err(|_| Status::unauthenticated("Invalid token"))?;

    Ok((token.to_string(), token_data.claims))
}

#[derive(Debug, Deserialize, Serialize)]
pub struct Claims {
    pub sub: String,
    pub exp: usize,
    // pub preferred_username: String,
}

impl From<grpc::TypedValue> for SlotValue {
    fn from(value: grpc::TypedValue) -> Self {
        match value.kind {
            Some(grpc::typed_value::Kind::BoolValue(v)) => SlotValue::Value(JsonValue::Bool(v)),
            Some(grpc::typed_value::Kind::NumberValue(v)) => SlotValue::Value(JsonValue::Number(
                serde_json::Number::from_f64(v).expect("should be a f64"),
            )),
            Some(grpc::typed_value::Kind::StringValue(v)) => SlotValue::Value(JsonValue::String(v)),
            Some(grpc::typed_value::Kind::File(entry)) => SlotValue::File(entry.into()),
            None => panic!("didn't get typed value"),
        }
    }
}

#[tonic::async_trait]
impl DataplayerService for Dataplayer {
    type MonitorStateStream = ReceiverStream<Result<MonitorStateResponse, Status>>;

    async fn launch_tool(
        &self,
        req: Request<LaunchToolRequest>,
    ) -> Result<Response<LaunchToolResponse>, Status> {
        // tracing::info!("Got a request to launch tool: {req:?}");
        let (token, _) = get_token_and_claims_from_request(&req).unwrap();
        let req = req.get_ref();
        let id = &req.tool_id;

        let slots = req
            .slots_mapping
            .clone()
            .into_iter()
            .map(|(k, v)| {
                let val = match v.kind {
                    Some(kind) => match kind {
                        grpc::typed_value::Kind::StringValue(v) => {
                            SlotValue::Value(JsonValue::String(v))
                        }
                        grpc::typed_value::Kind::NumberValue(v) => SlotValue::Value(
                            JsonValue::Number(serde_json::Number::from_f64(v).unwrap()),
                        ),
                        grpc::typed_value::Kind::BoolValue(v) => {
                            SlotValue::Value(JsonValue::Bool(v))
                        }
                        grpc::typed_value::Kind::File(file_entry) => {
                            SlotValue::File(file_entry.into())
                        }
                    },
                    None => panic!("TypedValue.kind is None"),
                };
                (k, val)
            })
            .collect::<HashMap<SlotName, SlotValue>>();

        let files = req
            .files
            .clone()
            .into_iter()
            .map(|(k, f)| (k, f.into()))
            .collect();

        let tool_meta = self.tool_source.get_tool(id).await.unwrap();

        let hdataset = req.dataset.clone().expect("valid dataset handle");
        let launch_inp = LaunchInput {
            dataset: DatasetHandle {
                url: hdataset.url,
                title: hdataset.title,
                description: hdataset.description,
            },
            slots,
            files,
        };
        let grpc_user_info = req.user_info.clone().expect("no user_info passing");

        let api_keys = &req.api_keys;

        let task_id = self
            .dispatcher
            .launch(
                &grpc_user_info.into(),
                &token,
                &tool_meta,
                &launch_inp,
                api_keys,
            )
            .await
            .map_err(launch_error_to_status)?;

        Ok(Response::new(LaunchToolResponse {
            handler_id: task_id.to_string(),
        }))
    }

    async fn query(
        &self,
        req: Request<QueryUserRequest>,
    ) -> Result<Response<QueryUserResponse>, Status> {
        let (token, claims) = get_token_and_claims_from_request(&req).unwrap();
        let tools = self.dispatcher.query_tasks(&claims.sub).await.unwrap();
        let tools = tools.into_iter().map(|t| t.into()).collect::<Vec<_>>();
        Ok(Response::new(QueryUserResponse { ths: tools }))
    }

    async fn get_artifact(
        &self,
        req: Request<GetArtifactRequest>,
    ) -> Result<Response<GetArtifactResponse>, Status> {
        let req = req.get_ref();
        let handler_id = &req.handler_id;
        let handler_id = Uuid::from_str(handler_id).expect("handler_id is from launch call");
        // TODO: check the state of the tool is ready.
        let state = self.dispatcher.get_state(&handler_id).await.unwrap();
        if !matches!(state, ToolState::Ready) {
            return Err(Status::internal("tool not ready"));
        }
        let artifact = self.dispatcher.get_artifact(&handler_id).await.unwrap();

        let ep = match artifact {
            Artifact::HostedTool { callback } => {
                let hosted_tool = grpc::HostedTool {
                    callback_url: callback.to_string(),
                };
                EntryPoint::Hosted(hosted_tool)
            }
            Artifact::EoscInlineTool { callback } => {
                let hosted_tool = grpc::EoscInlineTool {
                    callback_url: callback.to_string(),
                };
                EntryPoint::EoscInline(hosted_tool)
            }
            Artifact::FailedTool => {
                let failed_tool = grpc::FailedTool {};
                EntryPoint::Failed(failed_tool)
            }
        };

        Ok(Response::new(GetArtifactResponse {
            entry_point: Some(ep),
        }))
    }

    async fn get_state(
        &self,
        req: Request<GetStateRequest>,
    ) -> Result<Response<GetStateResponse>, Status> {
        let req = req.get_ref();
        let handler_id = &req.task_uuid;
        let handler_id = Uuid::from_str(handler_id).expect("invalid task uuid");
        let tool_state = self.dispatcher.get_state(&handler_id).await.unwrap();

        Ok(Response::new(GetStateResponse {
            status: Some(tool_state.into()),
        }))
    }

    async fn monitor_state(
        &self,
        req: Request<MonitorStateRequest>,
    ) -> Result<Response<Self::MonitorStateStream>, Status> {
        let (tx, rx) = mpsc::channel(16);

        tokio::spawn(async move {
            tx.send(Ok(MonitorStateResponse {
                status: Some(ToolState::Ready.into()),
            }))
            .await
            .ok();
        });

        Ok(Response::new(ReceiverStream::new(rx)))
    }

    async fn drop(&self, req: Request<DropRequest>) -> Result<Response<DropResponse>, Status> {
        todo!()
    }
}

// FIXME: look at EC2 etc, to have a better list of required fields
#[derive(Debug)]
struct EnvResource {
    num_cpu: u32,
    num_ram: u64,
}

/// Config for how to launch the VRE, these are specifically for e.g. `.binder`.
/// The resource description is independent of this config.
/// The request packager do not (should not??, but if tool-registry also strong typed, maybe I can
/// constructed the type easily here??) know the exact format of the config. The format is
/// encoded in the tool-registry and know b
/// TODO: if the overall architecture and tech stack can not change (ask Enol whether he want to
/// uptake the grpc in more broad scope in dispacher and tool-registry). Otherwise, check if
/// RO-crate can provide such level of schema check.
#[derive(Debug)]
struct Config {
    inner: serde_json::Value,
}

#[derive(Debug)]
pub enum VirtualResearchEnv {
    // tool that opened inline in the page.
    EoscInline {
        id: String,
        version: String,
    },

    // tool that redirect to 3rd-party site with the selected files
    // such tools are very lightweight and do not need to specify resources.
    BrowserNative {
        id: String,
        files: Vec<PathBuf>,
    },

    // tool that need VM resources and have resources attached (e.g. RRP, Galaxy)
    Hosted {
        id: String,
        version: String,
        // TODO: String is too vague, here I expect a describle requirements on configs and
        // required files, that the server side can use to validate.
        requirements: Vec<String>,
    },

    // (planned):
    // Hosted but required resources provided
    // - allow to allocating using EOSC resources.
    // - allow to asking for tools that provide resourecs.
    // I have a felling that this should be a special type of vre, because in the Assembler
    // service, I make it non-stream rpc call, the resource requests need back and forth comm
    // between client and server, therefore better managed with bilateral streams.
    HostedWithoutRes {
        id: String,
        config: Option<Config>,
        files: Vec<PathBuf>,
        res: EnvResource,
    },
}

// impl VirtualResearchEnv {
//     pub fn attach_files(files: &Vec<FileEntry>) {
//         todo!()
//     }
// }

// TODO: have a protobuf defined for the VirtualResearchEnv and mapping conversion here
//
// impl From<proto::VirtualResearchEnv> for VirtualResearchEnv {
//     fn from(value: proto::VirtualResearchEnv) -> Self {
//         match value {
//             =>
//             =>
//             =>
//             =>
//         }
//     }
// }

// server side call this function to assemble a payload that can send to downstream dispacher
// XXX: the return type is a very generic json, I probably want a crate to handle ro-crate
// specificly.
fn assemble_vre_request(vre: &VirtualResearchEnv) -> serde_json::Value {
    match vre {
        VirtualResearchEnv::EoscInline { .. } => todo!(),
        VirtualResearchEnv::BrowserNative { .. } => todo!(),
        VirtualResearchEnv::Hosted { .. } => todo!(),
        VirtualResearchEnv::HostedWithoutRes { .. } => todo!(),
    }
}

#[cfg(test)]
mod match_by_record_tests {
    use super::*;
    use std::sync::Mutex;

    #[test]
    fn prefers_the_english_description() {
        let descriptions = json!([
            {"description": "Beschreibung", "lang": "de"},
            {"description": "Soil aggregate breakdown.", "lang": "en"},
        ]);
        assert_eq!(
            description_for_matching(&descriptions).as_deref(),
            Some("Soil aggregate breakdown.")
        );
    }

    #[test]
    fn falls_back_to_the_first_description() {
        let descriptions = json!([
            {"description": "Beschreibung", "lang": "de"},
            {"description": "Description", "lang": "fr"},
        ]);
        assert_eq!(
            description_for_matching(&descriptions).as_deref(),
            Some("Beschreibung")
        );
    }

    #[test]
    fn returns_plain_text() {
        let descriptions = json!([{
            "description": "<p>Leaf area&nbsp;index<br/>for p < 0.05 &amp; more</p>\n\n<!-- note -->",
        }]);
        assert_eq!(
            description_for_matching(&descriptions).as_deref(),
            Some("Leaf area index for p < 0.05 & more")
        );
    }

    #[test]
    fn caps_the_length() {
        let descriptions = json!([{"description": "é".repeat(MAX_MATCH_TEXT_CHARS + 10)}]);
        let text = description_for_matching(&descriptions).unwrap();
        assert_eq!(text.chars().count(), MAX_MATCH_TEXT_CHARS);
    }

    #[test]
    fn nothing_to_match_without_a_description() {
        assert_eq!(description_for_matching(&JsonValue::Null), None);
        assert_eq!(description_for_matching(&json!([])), None);
        assert_eq!(
            description_for_matching(&json!([{"description": " <br> "}])),
            None
        );
    }

    /// Records the texts it is asked to match and finds no tools.
    #[derive(Default)]
    struct RecordingTools {
        queries: Mutex<Vec<String>>,
    }

    #[async_trait::async_trait]
    impl ToolSource for RecordingTools {
        async fn search_tools_by_text(&self, _text: &str) -> anyhow::Result<Vec<ToolMeta>> {
            unimplemented!()
        }

        async fn find_tools(&self, search: ToolSearch<'_>) -> anyhow::Result<Vec<ToolMeta>> {
            self.queries.lock().unwrap().push(search.query.to_string());
            Ok(vec![])
        }

        async fn get_tool(&self, _id: &str) -> anyhow::Result<ToolMeta> {
            unimplemented!()
        }
    }

    /// One record, `https://example.org/oai` + `rec-1`, with the given descriptions.
    struct OneRecord(JsonValue);

    #[async_trait::async_trait]
    impl RecordSource for OneRecord {
        async fn record_descriptions(
            &self,
            harvest_url: &str,
            record_identifier: &str,
        ) -> anyhow::Result<Option<JsonValue>> {
            Ok(
                (harvest_url == "https://example.org/oai" && record_identifier == "rec-1")
                    .then(|| self.0.clone()),
            )
        }
    }

    struct BrokenDb;

    #[async_trait::async_trait]
    impl RecordSource for BrokenDb {
        async fn record_descriptions(&self, _: &str, _: &str) -> anyhow::Result<Option<JsonValue>> {
            anyhow::bail!("password authentication failed for user \"coordinator\"")
        }
    }

    fn request(harvest_url: &str, record_identifier: &str) -> Request<MatchToolsByRecordRequest> {
        Request::new(MatchToolsByRecordRequest {
            harvest_url: harvest_url.to_string(),
            record_identifier: record_identifier.to_string(),
        })
    }

    #[tokio::test]
    async fn matches_on_the_records_description() {
        let tools = Arc::new(RecordingTools::default());
        let records = Arc::new(OneRecord(
            json!([{"description": "<b>Soil</b> data", "lang": "en"}]),
        ));
        let service = ToolDatabase::new(tools.clone(), records);

        let response = service
            .match_tools_by_record(request(" https://example.org/oai ", "rec-1"))
            .await
            .unwrap();

        assert!(response.get_ref().tools.is_empty());
        assert_eq!(
            *tools.queries.lock().unwrap(),
            vec!["Soil data".to_string()]
        );
    }

    #[tokio::test]
    async fn unknown_record_is_not_found() {
        let tools = Arc::new(RecordingTools::default());
        let service = ToolDatabase::new(tools.clone(), Arc::new(OneRecord(json!([]))));

        let status = service
            .match_tools_by_record(request("https://example.org/oai", "rec-2"))
            .await
            .unwrap_err();

        assert_eq!(status.code(), tonic::Code::NotFound);
        assert!(tools.queries.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn record_without_description_matches_nothing() {
        let tools = Arc::new(RecordingTools::default());
        let service = ToolDatabase::new(tools.clone(), Arc::new(OneRecord(JsonValue::Null)));

        let response = service
            .match_tools_by_record(request("https://example.org/oai", "rec-1"))
            .await
            .unwrap();

        assert!(response.get_ref().tools.is_empty());
        assert!(tools.queries.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn missing_key_is_invalid() {
        let service = ToolDatabase::new(
            Arc::new(RecordingTools::default()),
            Arc::new(OneRecord(json!([]))),
        );

        let status = service
            .match_tools_by_record(request("https://example.org/oai", "  "))
            .await
            .unwrap_err();

        assert_eq!(status.code(), tonic::Code::InvalidArgument);
    }

    #[tokio::test]
    async fn database_errors_stay_out_of_the_response() {
        let service = ToolDatabase::new(Arc::new(RecordingTools::default()), Arc::new(BrokenDb));

        let status = service
            .match_tools_by_record(request("https://example.org/oai", "rec-1"))
            .await
            .unwrap_err();

        assert_eq!(status.code(), tonic::Code::Unavailable);
        assert!(!status.message().contains("coordinator"));
    }
}
