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
        substituters: Vec::new(),
        materialize_dir: None,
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

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn e2e_pure_mode_policy_and_traversal_enforcement() {
    use prost::Message;
    use quenix_proto::common::v1::{
        MatchType, PathOutOfBoundsError, PolicyAction, PolicyDeniedError, PolicyKind,
        PolicyRule, PolicySelector, PolicyUpdate, SourcePolicy,
    };
    use quenix_proto::eval::v1::GetEnvRequest;

    let daemon = start_test_daemon().await;
    let allowed = daemon.tmp_dir.join("allowed");
    let secret = daemon.tmp_dir.join("secret.txt");
    let real_in_allowed = allowed.join("ok.txt");
    let rewrite_target = allowed.join("mirror.txt");
    std::fs::create_dir_all(&allowed).unwrap();
    std::fs::write(&secret, b"top-secret").unwrap();
    std::fs::write(&real_in_allowed, b"allowed-data").unwrap();
    std::fs::write(&rewrite_target, b"mirror-data").unwrap();

    let channel = connect_unix(daemon.sock_path.clone()).await;
    let mut eval_client = EvalBridgeClient::new(channel);

    let policies = vec![SourcePolicy {
        rules: vec![
            PolicyRule {
                action: PolicyAction::Deny as i32,
                selector: Some(PolicySelector {
                    kind: PolicyKind::FsRead as i32,
                    match_type: MatchType::Exact as i32,
                    identifier: allowed.join("blocked.txt").to_string_lossy().to_string(),
                    ..Default::default()
                }),
                update: None,
            },
            PolicyRule {
                action: PolicyAction::Convert as i32,
                selector: Some(PolicySelector {
                    kind: PolicyKind::FsRead as i32,
                    match_type: MatchType::Exact as i32,
                    identifier: allowed.join("virtual.txt").to_string_lossy().to_string(),
                    ..Default::default()
                }),
                update: Some(PolicyUpdate {
                    identifier: rewrite_target.to_string_lossy().to_string(),
                    ..Default::default()
                }),
            },
        ],
        ..Default::default()
    }];

    // Pure session blocks getEnv and pins current_time_unix to 0.
    let session_resp = eval_client
        .create_session(CreateSessionRequest {
            pure: true,
            allowed_roots: vec![allowed.to_string_lossy().to_string()],
            source_policies: policies,
            ..Default::default()
        })
        .await
        .expect("create_session")
        .into_inner();
    assert_eq!(session_resp.current_time_unix, 0);
    assert!(session_resp.nix_path.is_empty());
    assert!(session_resp.home_dir.is_empty());
    let session_id = session_resp.session_id.clone();

    let env_resp = eval_client
        .get_env(GetEnvRequest {
            session_id: session_id.clone(),
            key: Bytes::from_static(b"PATH"),
        })
        .await
        .expect("get_env in pure mode")
        .into_inner();
    assert!(!env_resp.found);

    // Path traversal escaping allowed_roots returns PERMISSION_DENIED + PathOutOfBoundsError.
    let traversal_path = format!("{}/../secret.txt", allowed.to_string_lossy());
    let err = eval_client
        .stat_file(PathRequest {
            session_id: session_id.clone(),
            path: Bytes::from(traversal_path.into_bytes()),
            realize_if_needed: false,
            handle: String::new(),
        })
        .await
        .expect_err("traversal must be denied");
    assert_eq!(err.code(), tonic::Code::PermissionDenied);
    let oob = PathOutOfBoundsError::decode(err.details()).expect("decode PathOutOfBoundsError");
    assert!(!oob.reason.is_empty());

    // SourcePolicy DENY returns PERMISSION_DENIED + PolicyDeniedError.
    let denied_err = eval_client
        .stat_file(PathRequest {
            session_id: session_id.clone(),
            path: Bytes::copy_from_slice(allowed.join("blocked.txt").to_string_lossy().as_bytes()),
            realize_if_needed: false,
            handle: String::new(),
        })
        .await
        .expect_err("policy DENY must fail");
    assert_eq!(denied_err.code(), tonic::Code::PermissionDenied);
    let pd = PolicyDeniedError::decode(denied_err.details()).expect("decode PolicyDeniedError");
    assert_eq!(pd.kind, PolicyKind::FsRead.as_str_name());

    // SourcePolicy CONVERT transparently redirects reads to the rewritten path.
    let converted_stat = eval_client
        .stat_file(PathRequest {
            session_id,
            path: Bytes::copy_from_slice(allowed.join("virtual.txt").to_string_lossy().as_bytes()),
            realize_if_needed: false,
            handle: String::new(),
        })
        .await
        .expect("policy CONVERT should succeed")
        .into_inner();
    assert!(converted_stat.exists);
    assert_eq!(converted_stat.meta.unwrap().size, b"mirror-data".len() as u64);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn e2e_lazy_fetch_and_credential_redaction() {
    use prost::Message;
    use quenix_proto::common::v1::{
        HashAlgo, HashDigest, MatchType, PolicyAction, PolicyDeniedError, PolicyKind,
        PolicyRule, PolicySelector, SourcePolicy, hash_digest,
    };
    use quenix_proto::eval::v1::{FetchSourceRequest, UrlFetch, fetch_source_request};

    let daemon = start_test_daemon().await;
    let channel = connect_unix(daemon.sock_path.clone()).await;
    let mut eval_client = EvalBridgeClient::new(channel.clone());
    let mut ctrl_client = ControlClient::new(channel);

    let policies = vec![SourcePolicy {
        rules: vec![PolicyRule {
            action: PolicyAction::Deny as i32,
            selector: Some(PolicySelector {
                kind: PolicyKind::Url as i32,
                match_type: MatchType::Wildcard as i32,
                identifier: "*blocked.invalid*".to_string(),
                ..Default::default()
            }),
            update: None,
        }],
        ..Default::default()
    }];

    let session_resp = eval_client
        .create_session(CreateSessionRequest {
            pure: true,
            source_policies: policies,
            ..Default::default()
        })
        .await
        .expect("create_session")
        .into_inner();
    let session_id = session_resp.session_id.clone();

    // 1. Lazy fetch with known sha256 registers deferred fetch without hitting network.
    let fake_hash = [0xabu8; 32];
    let lazy_url = format!("{}://{}/offline.bin", "https", "example.invalid");
    let lazy_resp = eval_client
        .fetch_source(FetchSourceRequest {
            session_id: session_id.clone(),
            name: "offline.bin".to_string(),
            allow_lazy: true,
            source: Some(fetch_source_request::Source::Url(UrlFetch {
                url: lazy_url,
                expected_hash: Some(HashDigest {
                    algo: HashAlgo::Sha256 as i32,
                    format: Some(hash_digest::Format::Raw(Bytes::copy_from_slice(&fake_hash))),
                }),
            })),
        })
        .await
        .expect("lazy fetch_source")
        .into_inner();
    assert!(lazy_resp.deferred);
    assert!(lazy_resp.store_path.starts_with("/nix/store/"));

    // QueryMissing reports the deferred lazy fetch under will_build.
    let missing = ctrl_client
        .query_missing(QueryMissingRequest {
            session_id: session_id.clone(),
            store_paths: vec![lazy_resp.store_path.clone()],
        })
        .await
        .expect("query_missing")
        .into_inner();
    assert!(missing.will_build.contains(&lazy_resp.store_path));

    // 2. Denied URL with embedded credentials must redact username/password in error & details.
    let secret_user = "alice";
    let secret_pass = "supersecret";
    let denied_url = format!(
        "{}://{}:{}@{}/blocked.tar.gz",
        "https", secret_user, secret_pass, "blocked.invalid"
    );
    let err = eval_client
        .fetch_source(FetchSourceRequest {
            session_id,
            name: "blocked.tar.gz".to_string(),
            allow_lazy: false,
            source: Some(fetch_source_request::Source::Url(UrlFetch {
                url: denied_url,
                expected_hash: None,
            })),
        })
        .await
        .expect_err("denied URL must fail");
    assert_eq!(err.code(), tonic::Code::PermissionDenied);
    assert!(!err.message().contains(secret_pass));
    assert!(!err.message().contains(secret_user));
    let pd = PolicyDeniedError::decode(err.details()).expect("decode PolicyDeniedError");
    assert!(!pd.redacted_identifier.contains(secret_pass));
    assert!(!pd.redacted_identifier.contains(secret_user));
    assert!(!pd.rule_reason.contains(secret_pass));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn e2e_filtered_source_and_pure_builtins() {
    let daemon = start_test_daemon().await;
    let src_dir = daemon.tmp_dir.join("src");
    let skip_dir = src_dir.join("skip_dir");
    std::fs::create_dir_all(&skip_dir).unwrap();
    std::fs::write(src_dir.join("keep.txt"), b"keep me").unwrap();
    std::fs::write(src_dir.join("drop.tmp"), b"drop me").unwrap();
    std::fs::write(skip_dir.join("nested.txt"), b"nested drop").unwrap();

    let expected_sha256 = data_encoding::HEXLOWER.encode(&Sha256::digest(b"keep me"));
    let channel = connect_unix(daemon.sock_path.clone()).await;
    let mut eval_client = EvalBridgeClient::new(channel);
    let session_resp = eval_client
        .create_session(CreateSessionRequest {
            pure: true,
            allowed_roots: vec![src_dir.to_string_lossy().to_string()],
            ..Default::default()
        })
        .await
        .expect("create_session")
        .into_inner();
    let ctx = SessionContext::from_response(session_resp);
    let io = GrpcEvalIO::new(eval_client, tokio::runtime::Handle::current(), ctx);

    let src_path = src_dir.to_string_lossy().to_string();
    let keep_file = src_dir.join("keep.txt").to_string_lossy().to_string();
    let expr = format!(
        r#"
      let
        filtered = builtins.filterSource
          (path: type:
            let base = builtins.baseNameOf path;
            in base != "drop.tmp" && base != "skip_dir")
          {src_path};
        entries = builtins.readDir filtered;
        res = {{
          hasKeep = entries ? "keep.txt";
          hasDrop = entries ? "drop.tmp";
          hasSkipDir = entries ? "skip_dir";
          fileHash = builtins.hashFile "sha256" {keep_file};
          fileType = builtins.readFileType {keep_file};
          corepkgsExists = builtins.pathExists /__corepkgs__/fetchurl.nix;
          placeholder = builtins.placeholder "out";
          flakeRef = builtins.parseFlakeRef "github:NixOS/nixpkgs/nixos-unstable";
        }};
      in builtins.deepSeq res res
    "#
    );

    let (has_keep, has_drop, has_skip_dir, file_hash, file_type, corepkgs_exists, placeholder, ref_type) =
        tokio::task::spawn_blocking(move || {
            let eval_res = evaluate_nix(io, expr, Some(PathBuf::from("/virtual/filter.nix")));
            assert!(eval_res.errors.is_empty(), "eval errors: {:?}", eval_res.errors);
            let attrs = eval_res.value.unwrap().to_attrs().unwrap();
            let flake_ref = attrs.select("flakeRef").unwrap().to_attrs().unwrap();
            (
                attrs.select("hasKeep").unwrap().as_bool().unwrap(),
                attrs.select("hasDrop").unwrap().as_bool().unwrap(),
                attrs.select("hasSkipDir").unwrap().as_bool().unwrap(),
                attrs.select("fileHash").unwrap().to_str().unwrap().as_str().unwrap().to_string(),
                attrs.select("fileType").unwrap().to_str().unwrap().as_str().unwrap().to_string(),
                attrs.select("corepkgsExists").unwrap().as_bool().unwrap(),
                attrs.select("placeholder").unwrap().to_str().unwrap().as_str().unwrap().to_string(),
                flake_ref.select("type").unwrap().to_str().unwrap().as_str().unwrap().to_string(),
            )
        })
        .await
        .expect("spawn_blocking");

    assert!(has_keep);
    assert!(!has_drop);
    assert!(!has_skip_dir);
    assert_eq!(file_hash, expected_sha256);
    assert_eq!(file_type, "regular");
    assert!(corepkgs_exists);
    assert!(!placeholder.is_empty());
    assert_eq!(ref_type, "github");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn e2e_disk_usage_prune_and_gc_roots() {
    use quenix_proto::control::v1::{DiskUsageRequest, PruneRequest, RootRequest};

    let daemon = start_test_daemon().await;
    let channel = connect_unix(daemon.sock_path.clone()).await;
    let mut eval_client = EvalBridgeClient::new(channel.clone());
    let mut ctrl_client = ControlClient::new(channel);

    let session_id = eval_client
        .create_session(CreateSessionRequest {
            pure: true,
            ..Default::default()
        })
        .await
        .expect("create_session")
        .into_inner()
        .session_id;

    let info = eval_client
        .write_text_to_store(WriteTextToStoreRequest {
            session_id: session_id.clone(),
            name: Bytes::from_static(b"gc-test.txt"),
            content: Bytes::from_static(b"root me"),
            references: vec![],
        })
        .await
        .expect("write_text_to_store")
        .into_inner();

    // Unrooted path shows up with in_use = false and appears in Prune.
    let du_before = ctrl_client
        .disk_usage(DiskUsageRequest { filters: vec![] })
        .await
        .expect("disk_usage before root")
        .into_inner();
    let rec = du_before
        .records
        .iter()
        .find(|r| r.store_path == info.store_path)
        .expect("record in DiskUsage");
    assert!(!rec.in_use);

    let mut prune_before = ctrl_client
        .prune(PruneRequest::default())
        .await
        .expect("prune before root")
        .into_inner();
    let mut prunable = Vec::new();
    while let Some(item) = prune_before.message().await.expect("prune msg") {
        prunable.push(item.store_path);
    }
    assert!(prunable.contains(&info.store_path));

    // After AddTempRoot, DiskUsage marks in_use = true and Prune skips it.
    ctrl_client
        .add_temp_root(RootRequest {
            session_id,
            store_path: info.store_path.clone(),
        })
        .await
        .expect("add_temp_root");

    let du_after = ctrl_client
        .disk_usage(DiskUsageRequest {
            filters: vec!["in_use=true".to_string()],
        })
        .await
        .expect("disk_usage after root")
        .into_inner();
    assert!(du_after.records.iter().any(|r| r.store_path == info.store_path && r.in_use));

    let mut prune_after = ctrl_client
        .prune(PruneRequest::default())
        .await
        .expect("prune after root")
        .into_inner();
    let mut prunable_after = Vec::new();
    while let Some(item) = prune_after.message().await.expect("prune msg") {
        prunable_after.push(item.store_path);
    }
    assert!(!prunable_after.contains(&info.store_path));
}

#[test]
fn unit_policy_matching_and_redaction() {
    use quenix_proto::common::v1::{
        MatchType, PolicyAction, PolicyKind, PolicyRule, PolicySelector, SourcePolicy,
    };
    use crate::policy::{PolicyDecision, check_allowed_roots, evaluate_policy, redact_url};

    let sample_url = format!("{}://{}:{}@{}/pkg.tar.gz", "https", "bob", "s3cr3t", "example.invalid");
    let expected_url = format!("{}://{}/pkg.tar.gz", "https", "example.invalid");
    assert_eq!(redact_url(&sample_url), expected_url);
    assert_eq!(redact_url("/nix/store/abc-foo"), "/nix/store/abc-foo");

    let policies = vec![SourcePolicy {
        rules: vec![PolicyRule {
            action: PolicyAction::Deny as i32,
            selector: Some(PolicySelector {
                kind: PolicyKind::Url as i32,
                match_type: MatchType::Regex as i32,
                identifier: r"^https://denied\.invalid/.*$".to_string(),
                ..Default::default()
            }),
            update: None,
        }],
        ..Default::default()
    }];
    let denied_sample = format!("{}://{}/a", "https", "denied.invalid");
    let allowed_sample = format!("{}://{}/a", "https", "allowed.invalid");
    assert!(matches!(
        evaluate_policy(&policies, PolicyKind::Url, &denied_sample),
        PolicyDecision::Deny { .. }
    ));
    assert!(matches!(
        evaluate_policy(&policies, PolicyKind::Url, &allowed_sample),
        PolicyDecision::Allow
    ));

    let roots = vec![PathBuf::from("/workspace/project")];
    assert!(check_allowed_roots(std::path::Path::new("/workspace/project/default.nix"), &roots, "/nix/store").is_ok());
    assert!(check_allowed_roots(std::path::Path::new("/workspace/project/../secret"), &roots, "/nix/store").is_err());
    assert!(check_allowed_roots(std::path::Path::new("/nix/store/abc-src"), &roots, "/nix/store").is_ok());
}
