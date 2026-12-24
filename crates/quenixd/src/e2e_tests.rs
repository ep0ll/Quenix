use std::path::PathBuf;
use std::time::Duration;

use bytes::Bytes;
use hyper_util::rt::TokioIo;
use nix_compat::nixbase32;
use nix_compat::store_path::StorePath;
use quenix_eval_client::{GrpcEvalIO, SessionContext, evaluate_nix};
use quenix_proto::caps;
use quenix_proto::control::v1::control_client::ControlClient;
use quenix_proto::control::v1::{
    AddToStoreNarHeader, AddToStoreNarRequest, BytesMessage, NarFromPathRequest,
    QueryDerivationOutputMapRequest, QueryMissingRequest, QueryPathFromHashPartRequest,
    QueryPathInfoRequest, ValidPathInfo, add_to_store_nar_request,
};
use quenix_proto::eval::v1::eval_bridge_client::EvalBridgeClient;
use quenix_proto::eval::v1::{CreateSessionRequest, PathRequest, WriteTextToStoreRequest};
use sha2::{Digest, Sha256};
use snix_build::buildservice;
use snix_castore::utils as castore_utils;
use snix_store::utils as store_utils;
use tokio::net::UnixStream;
use tonic::transport::{Channel, Endpoint, Server, Uri};
use tower::service_fn;
use url::Url;

use crate::service::QuenixService;
use crate::session::DaemonServices;

struct TestDaemon {
    sock_path: PathBuf,
    tmp_dir: PathBuf,
    _task: tokio::task::JoinHandle<()>,
}

impl Drop for TestDaemon {
    fn drop(&mut self) {
        self._task.abort();
        let _ = std::fs::remove_dir_all(&self.tmp_dir);
    }
}

async fn start_test_daemon() -> TestDaemon {
    let short_id = &uuid::Uuid::new_v4().simple().to_string()[..8];
    let tmp_dir = PathBuf::from(format!("/tmp/qx-{short_id}"));
    std::fs::create_dir_all(&tmp_dir).unwrap();
    let sock_path = tmp_dir.join("q.sock");

    let store_urls = store_utils::ServiceUrls {
        castore_service_addrs: castore_utils::ServiceUrls {
            blob_store_addr: Url::parse("memory:").unwrap(),
            chunk_store_addr: Url::parse("memory:").unwrap(),
            directory_service_addr: Url::parse("redb+memory:").unwrap(),
        },
        path_info_service_addr: Url::parse("redb+memory:").unwrap(),
    };

    let (_blob_store, _chunk_store, blob_engine, directory_service, path_info_service, nar_calculation_service) =
        store_utils::construct_services(store_urls)
            .await
            .expect("construct in-memory store services");

    let build_service = buildservice::from_addr("dummy:", blob_engine.clone(), directory_service.clone())
        .await
        .expect("construct dummy build service");

    let services = DaemonServices {
        blob_engine,
        directory_service,
        path_info_service,
        nar_calculation_service,
        build_service,
        max_concurrent_jobs: 2,
        max_concurrent_fetches: 2,
    };

    let svc = QuenixService::new("/nix/store".to_string(), "dummy:".to_string(), services);
    let uds = tokio::net::UnixListener::bind(&sock_path).expect("bind unix socket");
    let uds_stream = tokio_stream::wrappers::UnixListenerStream::new(uds);

    let task = tokio::spawn(async move {
        let _ = Server::builder()
            .add_service(
                quenix_proto::eval::v1::eval_bridge_server::EvalBridgeServer::new(svc.clone()),
            )
            .add_service(quenix_proto::control::v1::control_server::ControlServer::new(svc))
            .serve_with_incoming(uds_stream)
            .await;
    });

    // Brief yield so the server task begins accepting connections.
    tokio::time::sleep(Duration::from_millis(25)).await;

    TestDaemon {
        sock_path,
        tmp_dir,
        _task: task,
    }
}

async fn connect_unix(sock_path: PathBuf) -> Channel {
    let dummy_uri = Uri::builder()
        .scheme("http")
        .authority("localhost")
        .path_and_query("/")
        .build()
        .unwrap();
    Endpoint::from(dummy_uri)
        .connect_with_connector(service_fn(move |_: Uri| {
            let path = sock_path.clone();
            async move { Ok::<_, std::io::Error>(TokioIo::new(UnixStream::connect(path).await?)) }
        }))
        .await
        .expect("connect over unix socket")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn e2e_grpc_nar_and_parity_rpcs() {
    let daemon = start_test_daemon().await;
    let channel = connect_unix(daemon.sock_path.clone()).await;
    let mut eval_client = EvalBridgeClient::new(channel.clone());
    let mut ctrl_client = ControlClient::new(channel);

    // 1. CreateSession returns store_dir, current_dir, and CONTROL_SESSION_TUNNEL enabled.
    let session_resp = eval_client
        .create_session(CreateSessionRequest {
            pure: true,
            ..Default::default()
        })
        .await
        .expect("create_session")
        .into_inner();
    assert_eq!(session_resp.store_dir, "/nix/store");
    assert!(!session_resp.current_dir.is_empty());
    assert!(quenix_proto::has_cap(
        &session_resp.capabilities,
        caps::CONTROL_SESSION_TUNNEL
    ));
    let session_id = session_resp.session_id.clone();

    // 2. CanonicalizePath handles virtual path and real symlink.
    let virt = eval_client
        .canonicalize_path(PathRequest {
            session_id: session_id.clone(),
            path: Bytes::from_static(b"/__corepkgs__/fetchurl.nix"),
            realize_if_needed: false,
            handle: String::new(),
        })
        .await
        .expect("canonicalize virtual")
        .into_inner();
    assert_eq!(virt.canonical_path.as_ref(), b"/__corepkgs__/fetchurl.nix");

    let target_file = daemon.tmp_dir.join("real.txt");
    std::fs::write(&target_file, b"hello").unwrap();
    let link_path = daemon.tmp_dir.join("link.txt");
    std::os::unix::fs::symlink(&target_file, &link_path).unwrap();
    let expected_canon = std::fs::canonicalize(&target_file).unwrap();

    let real_canon = eval_client
        .canonicalize_path(PathRequest {
            session_id: session_id.clone(),
            path: Bytes::copy_from_slice(link_path.to_string_lossy().as_bytes()),
            realize_if_needed: false,
            handle: String::new(),
        })
        .await
        .expect("canonicalize symlink")
        .into_inner();
    assert_eq!(
        String::from_utf8_lossy(&real_canon.canonical_path),
        expected_canon.to_string_lossy()
    );

    // 3. WriteTextToStore -> QueryPathInfo -> QueryPathFromHashPart -> NarFromPath.
    let info = eval_client
        .write_text_to_store(WriteTextToStoreRequest {
            session_id: session_id.clone(),
            name: Bytes::from_static(b"hello.txt"),
            content: Bytes::from_static(b"hello quenix\n"),
            references: vec![],
        })
        .await
        .expect("write_text_to_store")
        .into_inner();
    let sp = StorePath::from_absolute_path(info.store_path.as_bytes()).expect("valid store path");

    let qpi = ctrl_client
        .query_path_info(QueryPathInfoRequest {
            store_path: info.store_path.clone(),
        })
        .await
        .expect("query_path_info")
        .into_inner();
    assert!(qpi.found);
    let valid_info = qpi.info.expect("ValidPathInfo");
    assert_eq!(valid_info.nar_size, info.nar_size);
    assert_eq!(valid_info.nar_sha256, info.nar_sha256);

    let by_b32 = ctrl_client
        .query_path_from_hash_part(QueryPathFromHashPartRequest {
            hash_part: nixbase32::encode(sp.digest()),
            raw_digest: Bytes::new(),
        })
        .await
        .expect("query_path_from_hash_part b32")
        .into_inner();
    assert!(by_b32.found);
    assert_eq!(by_b32.info.unwrap().store_path, info.store_path);

    let by_raw = ctrl_client
        .query_path_from_hash_part(QueryPathFromHashPartRequest {
            hash_part: String::new(),
            raw_digest: Bytes::copy_from_slice(sp.digest()),
        })
        .await
        .expect("query_path_from_hash_part raw")
        .into_inner();
    assert!(by_raw.found);

    // 4. NarFromPath streams exact NAR bytes matching nar_size & nar_sha256.
    let mut nar_stream = ctrl_client
        .nar_from_path(NarFromPathRequest {
            store_path: info.store_path.clone(),
        })
        .await
        .expect("nar_from_path")
        .into_inner();
    let mut nar_bytes = Vec::new();
    while let Some(chunk) = nar_stream.message().await.expect("nar chunk") {
        nar_bytes.extend_from_slice(&chunk.data);
    }
    assert_eq!(nar_bytes.len() as u64, info.nar_size);
    let actual_nar_sha256 = Sha256::digest(&nar_bytes);
    assert_eq!(actual_nar_sha256.as_slice(), info.nar_sha256.as_ref());

    // 5. AddToStoreNar rejects tampered hash and accepts valid NAR stream.
    let mut bad_info = valid_info.clone();
    bad_info.nar_sha256 = Bytes::from(vec![0u8; 32]);
    let bad_stream = futures::stream::iter(vec![
        AddToStoreNarRequest {
            kind: Some(add_to_store_nar_request::Kind::Header(AddToStoreNarHeader {
                info: Some(bad_info),
                repair: false,
                dont_check_sigs: true,
            })),
        },
        AddToStoreNarRequest {
            kind: Some(add_to_store_nar_request::Kind::Chunk(Bytes::from(
                nar_bytes.clone(),
            ))),
        },
    ]);
    assert!(
        ctrl_client.add_to_store_nar(bad_stream).await.is_err(),
        "tampered nar_sha256 must be rejected"
    );

    let good_stream = futures::stream::iter(vec![
        AddToStoreNarRequest {
            kind: Some(add_to_store_nar_request::Kind::Header(AddToStoreNarHeader {
                info: Some(ValidPathInfo {
                    store_path: valid_info.store_path.clone(),
                    nar_sha256: valid_info.nar_sha256.clone(),
                    nar_size: valid_info.nar_size,
                    references: valid_info.references.clone(),
                    deriver: valid_info.deriver.clone(),
                    signatures: valid_info.signatures.clone(),
                    ca: valid_info.ca.clone(),
                }),
                repair: false,
                dont_check_sigs: true,
            })),
        },
        AddToStoreNarRequest {
            kind: Some(add_to_store_nar_request::Kind::Chunk(Bytes::from(nar_bytes))),
        },
    ]);
    let uploaded = ctrl_client
        .add_to_store_nar(good_stream)
        .await
        .expect("valid add_to_store_nar")
        .into_inner();
    assert_eq!(uploaded.store_path, info.store_path);

    // 6. Control.Session tunnel Hello -> Ping/Pong -> RegisterRoot -> Close.
    let frames = vec![
        serde_json::json!({ "type": "hello", "session_id": session_id }),
        serde_json::json!({ "type": "ping", "seq": 7 }),
        serde_json::json!({ "type": "register_root", "store_path": info.store_path }),
        serde_json::json!({ "type": "close", "reason": "test done" }),
    ];
    let req_stream = futures::stream::iter(frames.into_iter().map(|f| BytesMessage {
        data: Bytes::from(serde_json::to_vec(&f).unwrap()),
    }));
    let mut resp_stream = ctrl_client
        .session(req_stream)
        .await
        .expect("control session")
        .into_inner();
    let mut responses = Vec::new();
    while let Some(msg) = resp_stream.message().await.expect("session resp") {
        let v: serde_json::Value = serde_json::from_slice(&msg.data).unwrap();
        responses.push(v);
    }
    assert_eq!(responses.len(), 3);
    assert_eq!(responses[0]["type"], "ack");
    assert_eq!(responses[0]["ok"], true);
    assert_eq!(responses[1]["type"], "pong");
    assert_eq!(responses[1]["seq"], 7);
    assert_eq!(responses[2]["type"], "ack");
    assert_eq!(responses[2]["ok"], true);

    // 7. QueryMissing recognizes already-stored path as not missing.
    let missing = ctrl_client
        .query_missing(QueryMissingRequest {
            session_id: session_id.clone(),
            store_paths: vec![info.store_path.clone()],
        })
        .await
        .expect("query_missing")
        .into_inner();
    assert!(missing.will_build.is_empty());
    assert!(missing.unknown.is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn e2e_eval_nix_curpos_tofile_and_derivation() {
    let daemon = start_test_daemon().await;
    let channel = connect_unix(daemon.sock_path.clone()).await;
    let mut eval_client = EvalBridgeClient::new(channel.clone());
    let mut ctrl_client = ControlClient::new(channel);

    let session_resp = eval_client
        .create_session(CreateSessionRequest {
            pure: true,
            ..Default::default()
        })
        .await
        .expect("create_session")
        .into_inner();
    let session_id = session_resp.session_id.clone();
    let ctx = SessionContext::from_response(session_resp);
    let rt = tokio::runtime::Handle::current();
    let io = GrpcEvalIO::new(eval_client, rt, ctx);

    let expr = r#"
      let
        f = builtins.toFile "greeting.txt" "hi from quenix";
        d = derivation {
          name = "sample";
          system = "x86_64-linux";
          builder = "/bin/sh";
          args = [ "-c" "echo ok > $out" ];
        };
      in let
        res = {
          pos = __curPos;
          file = f;
          drvPath = d.drvPath;
          outPath = d.outPath;
        };
      in builtins.deepSeq res res
    "#;

    let (has_pos_fields, drv_path, out_path) = tokio::task::spawn_blocking(move || {
        let res = evaluate_nix(io, expr, Some(PathBuf::from("/virtual/test.nix")));
        assert!(res.errors.is_empty(), "eval errors: {:?}", res.errors);

        let val = res.value.expect("evaluated value");
        let attrs = val.to_attrs().expect("attrset");

        let pos_attrs = attrs.select("pos").unwrap().to_attrs().unwrap();
        let has_pos = pos_attrs.select("file").is_some()
            && pos_attrs.select("line").is_some()
            && pos_attrs.select("column").is_some();

        let drv_path = attrs
            .select("drvPath")
            .unwrap()
            .to_contextful_str()
            .unwrap()
            .as_str()
            .unwrap()
            .to_string();
        let out_path = attrs
            .select("outPath")
            .unwrap()
            .to_contextful_str()
            .unwrap()
            .as_str()
            .unwrap()
            .to_string();
        (has_pos, drv_path, out_path)
    })
    .await
    .expect("spawn_blocking");
    assert!(has_pos_fields, "expected file, line, column in __curPos");
    assert!(drv_path.starts_with("/nix/store/") && drv_path.ends_with(".drv"));
    assert!(out_path.starts_with("/nix/store/"));

    // Confirm QueryDerivationOutputMap returns the exact outPath registered by derivationStrict.
    let out_map = ctrl_client
        .query_derivation_output_map(QueryDerivationOutputMapRequest {
            session_id,
            drv_path,
        })
        .await
        .expect("query_derivation_output_map")
        .into_inner();
    assert_eq!(
        out_map.outputs.get("out").map(String::as_str),
        Some(out_path.as_str())
    );
}
