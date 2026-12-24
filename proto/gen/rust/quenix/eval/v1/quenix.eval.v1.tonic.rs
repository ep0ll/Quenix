// @generated
/// Generated client implementations.
pub mod eval_bridge_client {
    #![allow(
        unused_variables,
        dead_code,
        missing_docs,
        clippy::wildcard_imports,
        clippy::let_unit_value,
    )]
    use tonic::codegen::*;
    use tonic::codegen::http::Uri;
    #[derive(Debug, Clone)]
    pub struct EvalBridgeClient<T> {
        inner: tonic::client::Grpc<T>,
    }
    impl EvalBridgeClient<tonic::transport::Channel> {
        /// Attempt to create a new client by connecting to a given endpoint.
        pub async fn connect<D>(dst: D) -> Result<Self, tonic::transport::Error>
        where
            D: TryInto<tonic::transport::Endpoint>,
            D::Error: Into<StdError>,
        {
            let conn = tonic::transport::Endpoint::new(dst)?.connect().await?;
            Ok(Self::new(conn))
        }
    }
    impl<T> EvalBridgeClient<T>
    where
        T: tonic::client::GrpcService<tonic::body::Body>,
        T::Error: Into<StdError>,
        T::ResponseBody: Body<Data = Bytes> + std::marker::Send + 'static,
        <T::ResponseBody as Body>::Error: Into<StdError> + std::marker::Send,
    {
        pub fn new(inner: T) -> Self {
            let inner = tonic::client::Grpc::new(inner);
            Self { inner }
        }
        pub fn with_origin(inner: T, origin: Uri) -> Self {
            let inner = tonic::client::Grpc::with_origin(inner, origin);
            Self { inner }
        }
        pub fn with_interceptor<F>(
            inner: T,
            interceptor: F,
        ) -> EvalBridgeClient<InterceptedService<T, F>>
        where
            F: tonic::service::Interceptor,
            T::ResponseBody: Default,
            T: tonic::codegen::Service<
                http::Request<tonic::body::Body>,
                Response = http::Response<
                    <T as tonic::client::GrpcService<tonic::body::Body>>::ResponseBody,
                >,
            >,
            <T as tonic::codegen::Service<
                http::Request<tonic::body::Body>,
            >>::Error: Into<StdError> + std::marker::Send + std::marker::Sync,
        {
            EvalBridgeClient::new(InterceptedService::new(inner, interceptor))
        }
        /// Compress requests with the given encoding.
        ///
        /// This requires the server to support it otherwise it might respond with an
        /// error.
        #[must_use]
        pub fn send_compressed(mut self, encoding: CompressionEncoding) -> Self {
            self.inner = self.inner.send_compressed(encoding);
            self
        }
        /// Enable decompressing responses.
        #[must_use]
        pub fn accept_compressed(mut self, encoding: CompressionEncoding) -> Self {
            self.inner = self.inner.accept_compressed(encoding);
            self
        }
        /// Limits the maximum size of a decoded message.
        ///
        /// Default: `4MB`
        #[must_use]
        pub fn max_decoding_message_size(mut self, limit: usize) -> Self {
            self.inner = self.inner.max_decoding_message_size(limit);
            self
        }
        /// Limits the maximum size of an encoded message.
        ///
        /// Default: `usize::MAX`
        #[must_use]
        pub fn max_encoding_message_size(mut self, limit: usize) -> Self {
            self.inner = self.inner.max_encoding_message_size(limit);
            self
        }
        pub async fn ping(
            &mut self,
            request: impl tonic::IntoRequest<super::PingRequest>,
        ) -> std::result::Result<tonic::Response<super::PongResponse>, tonic::Status> {
            self.inner
                .ready()
                .await
                .map_err(|e| {
                    tonic::Status::unknown(
                        format!("Service was not ready: {}", e.into()),
                    )
                })?;
            let codec = tonic_prost::ProstCodec::default();
            let path = http::uri::PathAndQuery::from_static(
                "/quenix.eval.v1.EvalBridge/Ping",
            );
            let mut req = request.into_request();
            req.extensions_mut()
                .insert(GrpcMethod::new("quenix.eval.v1.EvalBridge", "Ping"));
            self.inner.unary(req, path, codec).await
        }
        pub async fn create_session(
            &mut self,
            request: impl tonic::IntoRequest<super::CreateSessionRequest>,
        ) -> std::result::Result<
            tonic::Response<super::CreateSessionResponse>,
            tonic::Status,
        > {
            self.inner
                .ready()
                .await
                .map_err(|e| {
                    tonic::Status::unknown(
                        format!("Service was not ready: {}", e.into()),
                    )
                })?;
            let codec = tonic_prost::ProstCodec::default();
            let path = http::uri::PathAndQuery::from_static(
                "/quenix.eval.v1.EvalBridge/CreateSession",
            );
            let mut req = request.into_request();
            req.extensions_mut()
                .insert(GrpcMethod::new("quenix.eval.v1.EvalBridge", "CreateSession"));
            self.inner.unary(req, path, codec).await
        }
        pub async fn close_session(
            &mut self,
            request: impl tonic::IntoRequest<super::CloseSessionRequest>,
        ) -> std::result::Result<
            tonic::Response<super::CloseSessionResponse>,
            tonic::Status,
        > {
            self.inner
                .ready()
                .await
                .map_err(|e| {
                    tonic::Status::unknown(
                        format!("Service was not ready: {}", e.into()),
                    )
                })?;
            let codec = tonic_prost::ProstCodec::default();
            let path = http::uri::PathAndQuery::from_static(
                "/quenix.eval.v1.EvalBridge/CloseSession",
            );
            let mut req = request.into_request();
            req.extensions_mut()
                .insert(GrpcMethod::new("quenix.eval.v1.EvalBridge", "CloseSession"));
            self.inner.unary(req, path, codec).await
        }
        pub async fn path_exists(
            &mut self,
            request: impl tonic::IntoRequest<super::PathRequest>,
        ) -> std::result::Result<
            tonic::Response<super::PathExistsResponse>,
            tonic::Status,
        > {
            self.inner
                .ready()
                .await
                .map_err(|e| {
                    tonic::Status::unknown(
                        format!("Service was not ready: {}", e.into()),
                    )
                })?;
            let codec = tonic_prost::ProstCodec::default();
            let path = http::uri::PathAndQuery::from_static(
                "/quenix.eval.v1.EvalBridge/PathExists",
            );
            let mut req = request.into_request();
            req.extensions_mut()
                .insert(GrpcMethod::new("quenix.eval.v1.EvalBridge", "PathExists"));
            self.inner.unary(req, path, codec).await
        }
        pub async fn stat_file(
            &mut self,
            request: impl tonic::IntoRequest<super::PathRequest>,
        ) -> std::result::Result<
            tonic::Response<super::StatFileResponse>,
            tonic::Status,
        > {
            self.inner
                .ready()
                .await
                .map_err(|e| {
                    tonic::Status::unknown(
                        format!("Service was not ready: {}", e.into()),
                    )
                })?;
            let codec = tonic_prost::ProstCodec::default();
            let path = http::uri::PathAndQuery::from_static(
                "/quenix.eval.v1.EvalBridge/StatFile",
            );
            let mut req = request.into_request();
            req.extensions_mut()
                .insert(GrpcMethod::new("quenix.eval.v1.EvalBridge", "StatFile"));
            self.inner.unary(req, path, codec).await
        }
        pub async fn read_dir(
            &mut self,
            request: impl tonic::IntoRequest<super::PathRequest>,
        ) -> std::result::Result<
            tonic::Response<super::ReadDirResponse>,
            tonic::Status,
        > {
            self.inner
                .ready()
                .await
                .map_err(|e| {
                    tonic::Status::unknown(
                        format!("Service was not ready: {}", e.into()),
                    )
                })?;
            let codec = tonic_prost::ProstCodec::default();
            let path = http::uri::PathAndQuery::from_static(
                "/quenix.eval.v1.EvalBridge/ReadDir",
            );
            let mut req = request.into_request();
            req.extensions_mut()
                .insert(GrpcMethod::new("quenix.eval.v1.EvalBridge", "ReadDir"));
            self.inner.unary(req, path, codec).await
        }
        pub async fn open_file(
            &mut self,
            request: impl tonic::IntoRequest<super::OpenFileRequest>,
        ) -> std::result::Result<
            tonic::Response<tonic::codec::Streaming<super::FileChunk>>,
            tonic::Status,
        > {
            self.inner
                .ready()
                .await
                .map_err(|e| {
                    tonic::Status::unknown(
                        format!("Service was not ready: {}", e.into()),
                    )
                })?;
            let codec = tonic_prost::ProstCodec::default();
            let path = http::uri::PathAndQuery::from_static(
                "/quenix.eval.v1.EvalBridge/OpenFile",
            );
            let mut req = request.into_request();
            req.extensions_mut()
                .insert(GrpcMethod::new("quenix.eval.v1.EvalBridge", "OpenFile"));
            self.inner.server_streaming(req, path, codec).await
        }
        pub async fn hash_file(
            &mut self,
            request: impl tonic::IntoRequest<super::HashFileRequest>,
        ) -> std::result::Result<
            tonic::Response<super::HashFileResponse>,
            tonic::Status,
        > {
            self.inner
                .ready()
                .await
                .map_err(|e| {
                    tonic::Status::unknown(
                        format!("Service was not ready: {}", e.into()),
                    )
                })?;
            let codec = tonic_prost::ProstCodec::default();
            let path = http::uri::PathAndQuery::from_static(
                "/quenix.eval.v1.EvalBridge/HashFile",
            );
            let mut req = request.into_request();
            req.extensions_mut()
                .insert(GrpcMethod::new("quenix.eval.v1.EvalBridge", "HashFile"));
            self.inner.unary(req, path, codec).await
        }
        pub async fn canonicalize_path(
            &mut self,
            request: impl tonic::IntoRequest<super::PathRequest>,
        ) -> std::result::Result<
            tonic::Response<super::CanonicalizePathResponse>,
            tonic::Status,
        > {
            self.inner
                .ready()
                .await
                .map_err(|e| {
                    tonic::Status::unknown(
                        format!("Service was not ready: {}", e.into()),
                    )
                })?;
            let codec = tonic_prost::ProstCodec::default();
            let path = http::uri::PathAndQuery::from_static(
                "/quenix.eval.v1.EvalBridge/CanonicalizePath",
            );
            let mut req = request.into_request();
            req.extensions_mut()
                .insert(
                    GrpcMethod::new("quenix.eval.v1.EvalBridge", "CanonicalizePath"),
                );
            self.inner.unary(req, path, codec).await
        }
        pub async fn get_env(
            &mut self,
            request: impl tonic::IntoRequest<super::GetEnvRequest>,
        ) -> std::result::Result<tonic::Response<super::GetEnvResponse>, tonic::Status> {
            self.inner
                .ready()
                .await
                .map_err(|e| {
                    tonic::Status::unknown(
                        format!("Service was not ready: {}", e.into()),
                    )
                })?;
            let codec = tonic_prost::ProstCodec::default();
            let path = http::uri::PathAndQuery::from_static(
                "/quenix.eval.v1.EvalBridge/GetEnv",
            );
            let mut req = request.into_request();
            req.extensions_mut()
                .insert(GrpcMethod::new("quenix.eval.v1.EvalBridge", "GetEnv"));
            self.inner.unary(req, path, codec).await
        }
        pub async fn import_path(
            &mut self,
            request: impl tonic::IntoRequest<super::ImportPathRequest>,
        ) -> std::result::Result<
            tonic::Response<super::super::super::common::v1::StorePathInfo>,
            tonic::Status,
        > {
            self.inner
                .ready()
                .await
                .map_err(|e| {
                    tonic::Status::unknown(
                        format!("Service was not ready: {}", e.into()),
                    )
                })?;
            let codec = tonic_prost::ProstCodec::default();
            let path = http::uri::PathAndQuery::from_static(
                "/quenix.eval.v1.EvalBridge/ImportPath",
            );
            let mut req = request.into_request();
            req.extensions_mut()
                .insert(GrpcMethod::new("quenix.eval.v1.EvalBridge", "ImportPath"));
            self.inner.unary(req, path, codec).await
        }
        pub async fn write_text_to_store(
            &mut self,
            request: impl tonic::IntoRequest<super::WriteTextToStoreRequest>,
        ) -> std::result::Result<
            tonic::Response<super::super::super::common::v1::StorePathInfo>,
            tonic::Status,
        > {
            self.inner
                .ready()
                .await
                .map_err(|e| {
                    tonic::Status::unknown(
                        format!("Service was not ready: {}", e.into()),
                    )
                })?;
            let codec = tonic_prost::ProstCodec::default();
            let path = http::uri::PathAndQuery::from_static(
                "/quenix.eval.v1.EvalBridge/WriteTextToStore",
            );
            let mut req = request.into_request();
            req.extensions_mut()
                .insert(
                    GrpcMethod::new("quenix.eval.v1.EvalBridge", "WriteTextToStore"),
                );
            self.inner.unary(req, path, codec).await
        }
        pub async fn ingest_filtered_path(
            &mut self,
            request: impl tonic::IntoStreamingRequest<
                Message = super::FilteredIngestClientMessage,
            >,
        ) -> std::result::Result<
            tonic::Response<tonic::codec::Streaming<super::FilteredIngestServerMessage>>,
            tonic::Status,
        > {
            self.inner
                .ready()
                .await
                .map_err(|e| {
                    tonic::Status::unknown(
                        format!("Service was not ready: {}", e.into()),
                    )
                })?;
            let codec = tonic_prost::ProstCodec::default();
            let path = http::uri::PathAndQuery::from_static(
                "/quenix.eval.v1.EvalBridge/IngestFilteredPath",
            );
            let mut req = request.into_streaming_request();
            req.extensions_mut()
                .insert(
                    GrpcMethod::new("quenix.eval.v1.EvalBridge", "IngestFilteredPath"),
                );
            self.inner.streaming(req, path, codec).await
        }
        pub async fn fetch_source(
            &mut self,
            request: impl tonic::IntoRequest<super::FetchSourceRequest>,
        ) -> std::result::Result<
            tonic::Response<super::FetchSourceResponse>,
            tonic::Status,
        > {
            self.inner
                .ready()
                .await
                .map_err(|e| {
                    tonic::Status::unknown(
                        format!("Service was not ready: {}", e.into()),
                    )
                })?;
            let codec = tonic_prost::ProstCodec::default();
            let path = http::uri::PathAndQuery::from_static(
                "/quenix.eval.v1.EvalBridge/FetchSource",
            );
            let mut req = request.into_request();
            req.extensions_mut()
                .insert(GrpcMethod::new("quenix.eval.v1.EvalBridge", "FetchSource"));
            self.inner.unary(req, path, codec).await
        }
        pub async fn register_derivation(
            &mut self,
            request: impl tonic::IntoRequest<super::RegisterDerivationRequest>,
        ) -> std::result::Result<
            tonic::Response<super::RegisterDerivationResponse>,
            tonic::Status,
        > {
            self.inner
                .ready()
                .await
                .map_err(|e| {
                    tonic::Status::unknown(
                        format!("Service was not ready: {}", e.into()),
                    )
                })?;
            let codec = tonic_prost::ProstCodec::default();
            let path = http::uri::PathAndQuery::from_static(
                "/quenix.eval.v1.EvalBridge/RegisterDerivation",
            );
            let mut req = request.into_request();
            req.extensions_mut()
                .insert(
                    GrpcMethod::new("quenix.eval.v1.EvalBridge", "RegisterDerivation"),
                );
            self.inner.unary(req, path, codec).await
        }
        pub async fn realize_store_paths(
            &mut self,
            request: impl tonic::IntoRequest<super::RealizeStorePathsRequest>,
        ) -> std::result::Result<
            tonic::Response<tonic::codec::Streaming<super::RealizeUpdate>>,
            tonic::Status,
        > {
            self.inner
                .ready()
                .await
                .map_err(|e| {
                    tonic::Status::unknown(
                        format!("Service was not ready: {}", e.into()),
                    )
                })?;
            let codec = tonic_prost::ProstCodec::default();
            let path = http::uri::PathAndQuery::from_static(
                "/quenix.eval.v1.EvalBridge/RealizeStorePaths",
            );
            let mut req = request.into_request();
            req.extensions_mut()
                .insert(
                    GrpcMethod::new("quenix.eval.v1.EvalBridge", "RealizeStorePaths"),
                );
            self.inner.server_streaming(req, path, codec).await
        }
        pub async fn emit_warning(
            &mut self,
            request: impl tonic::IntoRequest<super::EmitWarningRequest>,
        ) -> std::result::Result<
            tonic::Response<super::EmitWarningResponse>,
            tonic::Status,
        > {
            self.inner
                .ready()
                .await
                .map_err(|e| {
                    tonic::Status::unknown(
                        format!("Service was not ready: {}", e.into()),
                    )
                })?;
            let codec = tonic_prost::ProstCodec::default();
            let path = http::uri::PathAndQuery::from_static(
                "/quenix.eval.v1.EvalBridge/EmitWarning",
            );
            let mut req = request.into_request();
            req.extensions_mut()
                .insert(GrpcMethod::new("quenix.eval.v1.EvalBridge", "EmitWarning"));
            self.inner.unary(req, path, codec).await
        }
    }
}
/// Generated server implementations.
pub mod eval_bridge_server {
    #![allow(
        unused_variables,
        dead_code,
        missing_docs,
        clippy::wildcard_imports,
        clippy::let_unit_value,
    )]
    use tonic::codegen::*;
    /// Generated trait containing gRPC methods that should be implemented for use with EvalBridgeServer.
    #[async_trait]
    pub trait EvalBridge: std::marker::Send + std::marker::Sync + 'static {
        async fn ping(
            &self,
            request: tonic::Request<super::PingRequest>,
        ) -> std::result::Result<tonic::Response<super::PongResponse>, tonic::Status>;
        async fn create_session(
            &self,
            request: tonic::Request<super::CreateSessionRequest>,
        ) -> std::result::Result<
            tonic::Response<super::CreateSessionResponse>,
            tonic::Status,
        >;
        async fn close_session(
            &self,
            request: tonic::Request<super::CloseSessionRequest>,
        ) -> std::result::Result<
            tonic::Response<super::CloseSessionResponse>,
            tonic::Status,
        >;
        async fn path_exists(
            &self,
            request: tonic::Request<super::PathRequest>,
        ) -> std::result::Result<
            tonic::Response<super::PathExistsResponse>,
            tonic::Status,
        >;
        async fn stat_file(
            &self,
            request: tonic::Request<super::PathRequest>,
        ) -> std::result::Result<
            tonic::Response<super::StatFileResponse>,
            tonic::Status,
        >;
        async fn read_dir(
            &self,
            request: tonic::Request<super::PathRequest>,
        ) -> std::result::Result<tonic::Response<super::ReadDirResponse>, tonic::Status>;
        /// Server streaming response type for the OpenFile method.
        type OpenFileStream: tonic::codegen::tokio_stream::Stream<
                Item = std::result::Result<super::FileChunk, tonic::Status>,
            >
            + std::marker::Send
            + 'static;
        async fn open_file(
            &self,
            request: tonic::Request<super::OpenFileRequest>,
        ) -> std::result::Result<tonic::Response<Self::OpenFileStream>, tonic::Status>;
        async fn hash_file(
            &self,
            request: tonic::Request<super::HashFileRequest>,
        ) -> std::result::Result<
            tonic::Response<super::HashFileResponse>,
            tonic::Status,
        >;
        async fn canonicalize_path(
            &self,
            request: tonic::Request<super::PathRequest>,
        ) -> std::result::Result<
            tonic::Response<super::CanonicalizePathResponse>,
            tonic::Status,
        >;
        async fn get_env(
            &self,
            request: tonic::Request<super::GetEnvRequest>,
        ) -> std::result::Result<tonic::Response<super::GetEnvResponse>, tonic::Status>;
        async fn import_path(
            &self,
            request: tonic::Request<super::ImportPathRequest>,
        ) -> std::result::Result<
            tonic::Response<super::super::super::common::v1::StorePathInfo>,
            tonic::Status,
        >;
        async fn write_text_to_store(
            &self,
            request: tonic::Request<super::WriteTextToStoreRequest>,
        ) -> std::result::Result<
            tonic::Response<super::super::super::common::v1::StorePathInfo>,
            tonic::Status,
        >;
        /// Server streaming response type for the IngestFilteredPath method.
        type IngestFilteredPathStream: tonic::codegen::tokio_stream::Stream<
                Item = std::result::Result<
                    super::FilteredIngestServerMessage,
                    tonic::Status,
                >,
            >
            + std::marker::Send
            + 'static;
        async fn ingest_filtered_path(
            &self,
            request: tonic::Request<tonic::Streaming<super::FilteredIngestClientMessage>>,
        ) -> std::result::Result<
            tonic::Response<Self::IngestFilteredPathStream>,
            tonic::Status,
        >;
        async fn fetch_source(
            &self,
            request: tonic::Request<super::FetchSourceRequest>,
        ) -> std::result::Result<
            tonic::Response<super::FetchSourceResponse>,
            tonic::Status,
        >;
        async fn register_derivation(
            &self,
            request: tonic::Request<super::RegisterDerivationRequest>,
        ) -> std::result::Result<
            tonic::Response<super::RegisterDerivationResponse>,
            tonic::Status,
        >;
        /// Server streaming response type for the RealizeStorePaths method.
        type RealizeStorePathsStream: tonic::codegen::tokio_stream::Stream<
                Item = std::result::Result<super::RealizeUpdate, tonic::Status>,
            >
            + std::marker::Send
            + 'static;
        async fn realize_store_paths(
            &self,
            request: tonic::Request<super::RealizeStorePathsRequest>,
        ) -> std::result::Result<
            tonic::Response<Self::RealizeStorePathsStream>,
            tonic::Status,
        >;
        async fn emit_warning(
            &self,
            request: tonic::Request<super::EmitWarningRequest>,
        ) -> std::result::Result<
            tonic::Response<super::EmitWarningResponse>,
            tonic::Status,
        >;
    }
    #[derive(Debug)]
    pub struct EvalBridgeServer<T> {
        inner: Arc<T>,
        accept_compression_encodings: EnabledCompressionEncodings,
        send_compression_encodings: EnabledCompressionEncodings,
        max_decoding_message_size: Option<usize>,
        max_encoding_message_size: Option<usize>,
    }
    impl<T> EvalBridgeServer<T> {
        pub fn new(inner: T) -> Self {
            Self::from_arc(Arc::new(inner))
        }
        pub fn from_arc(inner: Arc<T>) -> Self {
            Self {
                inner,
                accept_compression_encodings: Default::default(),
                send_compression_encodings: Default::default(),
                max_decoding_message_size: None,
                max_encoding_message_size: None,
            }
        }
        pub fn with_interceptor<F>(
            inner: T,
            interceptor: F,
        ) -> InterceptedService<Self, F>
        where
            F: tonic::service::Interceptor,
        {
            InterceptedService::new(Self::new(inner), interceptor)
        }
        /// Enable decompressing requests with the given encoding.
        #[must_use]
        pub fn accept_compressed(mut self, encoding: CompressionEncoding) -> Self {
            self.accept_compression_encodings.enable(encoding);
            self
        }
        /// Compress responses with the given encoding, if the client supports it.
        #[must_use]
        pub fn send_compressed(mut self, encoding: CompressionEncoding) -> Self {
            self.send_compression_encodings.enable(encoding);
            self
        }
        /// Limits the maximum size of a decoded message.
        ///
        /// Default: `4MB`
        #[must_use]
        pub fn max_decoding_message_size(mut self, limit: usize) -> Self {
            self.max_decoding_message_size = Some(limit);
            self
        }
        /// Limits the maximum size of an encoded message.
        ///
        /// Default: `usize::MAX`
        #[must_use]
        pub fn max_encoding_message_size(mut self, limit: usize) -> Self {
            self.max_encoding_message_size = Some(limit);
            self
        }
    }
    impl<T, B> tonic::codegen::Service<http::Request<B>> for EvalBridgeServer<T>
    where
        T: EvalBridge,
        B: Body + std::marker::Send + 'static,
        B::Error: Into<StdError> + std::marker::Send + 'static,
    {
        type Response = http::Response<tonic::body::Body>;
        type Error = std::convert::Infallible;
        type Future = BoxFuture<Self::Response, Self::Error>;
        fn poll_ready(
            &mut self,
            _cx: &mut Context<'_>,
        ) -> Poll<std::result::Result<(), Self::Error>> {
            Poll::Ready(Ok(()))
        }
        fn call(&mut self, req: http::Request<B>) -> Self::Future {
            match req.uri().path() {
                "/quenix.eval.v1.EvalBridge/Ping" => {
                    #[allow(non_camel_case_types)]
                    struct PingSvc<T: EvalBridge>(pub Arc<T>);
                    impl<T: EvalBridge> tonic::server::UnaryService<super::PingRequest>
                    for PingSvc<T> {
                        type Response = super::PongResponse;
                        type Future = BoxFuture<
                            tonic::Response<Self::Response>,
                            tonic::Status,
                        >;
                        fn call(
                            &mut self,
                            request: tonic::Request<super::PingRequest>,
                        ) -> Self::Future {
                            let inner = Arc::clone(&self.0);
                            let fut = async move {
                                <T as EvalBridge>::ping(&inner, request).await
                            };
                            Box::pin(fut)
                        }
                    }
                    let accept_compression_encodings = self.accept_compression_encodings;
                    let send_compression_encodings = self.send_compression_encodings;
                    let max_decoding_message_size = self.max_decoding_message_size;
                    let max_encoding_message_size = self.max_encoding_message_size;
                    let inner = self.inner.clone();
                    let fut = async move {
                        let method = PingSvc(inner);
                        let codec = tonic_prost::ProstCodec::default();
                        let mut grpc = tonic::server::Grpc::new(codec)
                            .apply_compression_config(
                                accept_compression_encodings,
                                send_compression_encodings,
                            )
                            .apply_max_message_size_config(
                                max_decoding_message_size,
                                max_encoding_message_size,
                            );
                        let res = grpc.unary(method, req).await;
                        Ok(res)
                    };
                    Box::pin(fut)
                }
                "/quenix.eval.v1.EvalBridge/CreateSession" => {
                    #[allow(non_camel_case_types)]
                    struct CreateSessionSvc<T: EvalBridge>(pub Arc<T>);
                    impl<
                        T: EvalBridge,
                    > tonic::server::UnaryService<super::CreateSessionRequest>
                    for CreateSessionSvc<T> {
                        type Response = super::CreateSessionResponse;
                        type Future = BoxFuture<
                            tonic::Response<Self::Response>,
                            tonic::Status,
                        >;
                        fn call(
                            &mut self,
                            request: tonic::Request<super::CreateSessionRequest>,
                        ) -> Self::Future {
                            let inner = Arc::clone(&self.0);
                            let fut = async move {
                                <T as EvalBridge>::create_session(&inner, request).await
                            };
                            Box::pin(fut)
                        }
                    }
                    let accept_compression_encodings = self.accept_compression_encodings;
                    let send_compression_encodings = self.send_compression_encodings;
                    let max_decoding_message_size = self.max_decoding_message_size;
                    let max_encoding_message_size = self.max_encoding_message_size;
                    let inner = self.inner.clone();
                    let fut = async move {
                        let method = CreateSessionSvc(inner);
                        let codec = tonic_prost::ProstCodec::default();
                        let mut grpc = tonic::server::Grpc::new(codec)
                            .apply_compression_config(
                                accept_compression_encodings,
                                send_compression_encodings,
                            )
                            .apply_max_message_size_config(
                                max_decoding_message_size,
                                max_encoding_message_size,
                            );
                        let res = grpc.unary(method, req).await;
                        Ok(res)
                    };
                    Box::pin(fut)
                }
                "/quenix.eval.v1.EvalBridge/CloseSession" => {
                    #[allow(non_camel_case_types)]
                    struct CloseSessionSvc<T: EvalBridge>(pub Arc<T>);
                    impl<
                        T: EvalBridge,
                    > tonic::server::UnaryService<super::CloseSessionRequest>
                    for CloseSessionSvc<T> {
                        type Response = super::CloseSessionResponse;
                        type Future = BoxFuture<
                            tonic::Response<Self::Response>,
                            tonic::Status,
                        >;
                        fn call(
                            &mut self,
                            request: tonic::Request<super::CloseSessionRequest>,
                        ) -> Self::Future {
                            let inner = Arc::clone(&self.0);
                            let fut = async move {
                                <T as EvalBridge>::close_session(&inner, request).await
                            };
                            Box::pin(fut)
                        }
                    }
                    let accept_compression_encodings = self.accept_compression_encodings;
                    let send_compression_encodings = self.send_compression_encodings;
                    let max_decoding_message_size = self.max_decoding_message_size;
                    let max_encoding_message_size = self.max_encoding_message_size;
                    let inner = self.inner.clone();
                    let fut = async move {
                        let method = CloseSessionSvc(inner);
                        let codec = tonic_prost::ProstCodec::default();
                        let mut grpc = tonic::server::Grpc::new(codec)
                            .apply_compression_config(
                                accept_compression_encodings,
                                send_compression_encodings,
                            )
                            .apply_max_message_size_config(
                                max_decoding_message_size,
                                max_encoding_message_size,
                            );
                        let res = grpc.unary(method, req).await;
                        Ok(res)
                    };
                    Box::pin(fut)
                }
                "/quenix.eval.v1.EvalBridge/PathExists" => {
                    #[allow(non_camel_case_types)]
                    struct PathExistsSvc<T: EvalBridge>(pub Arc<T>);
                    impl<T: EvalBridge> tonic::server::UnaryService<super::PathRequest>
                    for PathExistsSvc<T> {
                        type Response = super::PathExistsResponse;
                        type Future = BoxFuture<
                            tonic::Response<Self::Response>,
                            tonic::Status,
                        >;
                        fn call(
                            &mut self,
                            request: tonic::Request<super::PathRequest>,
                        ) -> Self::Future {
                            let inner = Arc::clone(&self.0);
                            let fut = async move {
                                <T as EvalBridge>::path_exists(&inner, request).await
                            };
                            Box::pin(fut)
                        }
                    }
                    let accept_compression_encodings = self.accept_compression_encodings;
                    let send_compression_encodings = self.send_compression_encodings;
                    let max_decoding_message_size = self.max_decoding_message_size;
                    let max_encoding_message_size = self.max_encoding_message_size;
                    let inner = self.inner.clone();
                    let fut = async move {
                        let method = PathExistsSvc(inner);
                        let codec = tonic_prost::ProstCodec::default();
                        let mut grpc = tonic::server::Grpc::new(codec)
                            .apply_compression_config(
                                accept_compression_encodings,
                                send_compression_encodings,
                            )
                            .apply_max_message_size_config(
                                max_decoding_message_size,
                                max_encoding_message_size,
                            );
                        let res = grpc.unary(method, req).await;
                        Ok(res)
                    };
                    Box::pin(fut)
                }
                "/quenix.eval.v1.EvalBridge/StatFile" => {
                    #[allow(non_camel_case_types)]
                    struct StatFileSvc<T: EvalBridge>(pub Arc<T>);
                    impl<T: EvalBridge> tonic::server::UnaryService<super::PathRequest>
                    for StatFileSvc<T> {
                        type Response = super::StatFileResponse;
                        type Future = BoxFuture<
                            tonic::Response<Self::Response>,
                            tonic::Status,
                        >;
                        fn call(
                            &mut self,
                            request: tonic::Request<super::PathRequest>,
                        ) -> Self::Future {
                            let inner = Arc::clone(&self.0);
                            let fut = async move {
                                <T as EvalBridge>::stat_file(&inner, request).await
                            };
                            Box::pin(fut)
                        }
                    }
                    let accept_compression_encodings = self.accept_compression_encodings;
                    let send_compression_encodings = self.send_compression_encodings;
                    let max_decoding_message_size = self.max_decoding_message_size;
                    let max_encoding_message_size = self.max_encoding_message_size;
                    let inner = self.inner.clone();
                    let fut = async move {
                        let method = StatFileSvc(inner);
                        let codec = tonic_prost::ProstCodec::default();
                        let mut grpc = tonic::server::Grpc::new(codec)
                            .apply_compression_config(
                                accept_compression_encodings,
                                send_compression_encodings,
                            )
                            .apply_max_message_size_config(
                                max_decoding_message_size,
                                max_encoding_message_size,
                            );
                        let res = grpc.unary(method, req).await;
                        Ok(res)
                    };
                    Box::pin(fut)
                }
                "/quenix.eval.v1.EvalBridge/ReadDir" => {
                    #[allow(non_camel_case_types)]
                    struct ReadDirSvc<T: EvalBridge>(pub Arc<T>);
                    impl<T: EvalBridge> tonic::server::UnaryService<super::PathRequest>
                    for ReadDirSvc<T> {
                        type Response = super::ReadDirResponse;
                        type Future = BoxFuture<
                            tonic::Response<Self::Response>,
                            tonic::Status,
                        >;
                        fn call(
                            &mut self,
                            request: tonic::Request<super::PathRequest>,
                        ) -> Self::Future {
                            let inner = Arc::clone(&self.0);
                            let fut = async move {
                                <T as EvalBridge>::read_dir(&inner, request).await
                            };
                            Box::pin(fut)
                        }
                    }
                    let accept_compression_encodings = self.accept_compression_encodings;
                    let send_compression_encodings = self.send_compression_encodings;
                    let max_decoding_message_size = self.max_decoding_message_size;
                    let max_encoding_message_size = self.max_encoding_message_size;
                    let inner = self.inner.clone();
                    let fut = async move {
                        let method = ReadDirSvc(inner);
                        let codec = tonic_prost::ProstCodec::default();
                        let mut grpc = tonic::server::Grpc::new(codec)
                            .apply_compression_config(
                                accept_compression_encodings,
                                send_compression_encodings,
                            )
                            .apply_max_message_size_config(
                                max_decoding_message_size,
                                max_encoding_message_size,
                            );
                        let res = grpc.unary(method, req).await;
                        Ok(res)
                    };
                    Box::pin(fut)
                }
                "/quenix.eval.v1.EvalBridge/OpenFile" => {
                    #[allow(non_camel_case_types)]
                    struct OpenFileSvc<T: EvalBridge>(pub Arc<T>);
                    impl<
                        T: EvalBridge,
                    > tonic::server::ServerStreamingService<super::OpenFileRequest>
                    for OpenFileSvc<T> {
                        type Response = super::FileChunk;
                        type ResponseStream = T::OpenFileStream;
                        type Future = BoxFuture<
                            tonic::Response<Self::ResponseStream>,
                            tonic::Status,
                        >;
                        fn call(
                            &mut self,
                            request: tonic::Request<super::OpenFileRequest>,
                        ) -> Self::Future {
                            let inner = Arc::clone(&self.0);
                            let fut = async move {
                                <T as EvalBridge>::open_file(&inner, request).await
                            };
                            Box::pin(fut)
                        }
                    }
                    let accept_compression_encodings = self.accept_compression_encodings;
                    let send_compression_encodings = self.send_compression_encodings;
                    let max_decoding_message_size = self.max_decoding_message_size;
                    let max_encoding_message_size = self.max_encoding_message_size;
                    let inner = self.inner.clone();
                    let fut = async move {
                        let method = OpenFileSvc(inner);
                        let codec = tonic_prost::ProstCodec::default();
                        let mut grpc = tonic::server::Grpc::new(codec)
                            .apply_compression_config(
                                accept_compression_encodings,
                                send_compression_encodings,
                            )
                            .apply_max_message_size_config(
                                max_decoding_message_size,
                                max_encoding_message_size,
                            );
                        let res = grpc.server_streaming(method, req).await;
                        Ok(res)
                    };
                    Box::pin(fut)
                }
                "/quenix.eval.v1.EvalBridge/HashFile" => {
                    #[allow(non_camel_case_types)]
                    struct HashFileSvc<T: EvalBridge>(pub Arc<T>);
                    impl<
                        T: EvalBridge,
                    > tonic::server::UnaryService<super::HashFileRequest>
                    for HashFileSvc<T> {
                        type Response = super::HashFileResponse;
                        type Future = BoxFuture<
                            tonic::Response<Self::Response>,
                            tonic::Status,
                        >;
                        fn call(
                            &mut self,
                            request: tonic::Request<super::HashFileRequest>,
                        ) -> Self::Future {
                            let inner = Arc::clone(&self.0);
                            let fut = async move {
                                <T as EvalBridge>::hash_file(&inner, request).await
                            };
                            Box::pin(fut)
                        }
                    }
                    let accept_compression_encodings = self.accept_compression_encodings;
                    let send_compression_encodings = self.send_compression_encodings;
                    let max_decoding_message_size = self.max_decoding_message_size;
                    let max_encoding_message_size = self.max_encoding_message_size;
                    let inner = self.inner.clone();
                    let fut = async move {
                        let method = HashFileSvc(inner);
                        let codec = tonic_prost::ProstCodec::default();
                        let mut grpc = tonic::server::Grpc::new(codec)
                            .apply_compression_config(
                                accept_compression_encodings,
                                send_compression_encodings,
                            )
                            .apply_max_message_size_config(
                                max_decoding_message_size,
                                max_encoding_message_size,
                            );
                        let res = grpc.unary(method, req).await;
                        Ok(res)
                    };
                    Box::pin(fut)
                }
                "/quenix.eval.v1.EvalBridge/CanonicalizePath" => {
                    #[allow(non_camel_case_types)]
                    struct CanonicalizePathSvc<T: EvalBridge>(pub Arc<T>);
                    impl<T: EvalBridge> tonic::server::UnaryService<super::PathRequest>
                    for CanonicalizePathSvc<T> {
                        type Response = super::CanonicalizePathResponse;
                        type Future = BoxFuture<
                            tonic::Response<Self::Response>,
                            tonic::Status,
                        >;
                        fn call(
                            &mut self,
                            request: tonic::Request<super::PathRequest>,
                        ) -> Self::Future {
                            let inner = Arc::clone(&self.0);
                            let fut = async move {
                                <T as EvalBridge>::canonicalize_path(&inner, request).await
                            };
                            Box::pin(fut)
                        }
                    }
                    let accept_compression_encodings = self.accept_compression_encodings;
                    let send_compression_encodings = self.send_compression_encodings;
                    let max_decoding_message_size = self.max_decoding_message_size;
                    let max_encoding_message_size = self.max_encoding_message_size;
                    let inner = self.inner.clone();
                    let fut = async move {
                        let method = CanonicalizePathSvc(inner);
                        let codec = tonic_prost::ProstCodec::default();
                        let mut grpc = tonic::server::Grpc::new(codec)
                            .apply_compression_config(
                                accept_compression_encodings,
                                send_compression_encodings,
                            )
                            .apply_max_message_size_config(
                                max_decoding_message_size,
                                max_encoding_message_size,
                            );
                        let res = grpc.unary(method, req).await;
                        Ok(res)
                    };
                    Box::pin(fut)
                }
                "/quenix.eval.v1.EvalBridge/GetEnv" => {
                    #[allow(non_camel_case_types)]
                    struct GetEnvSvc<T: EvalBridge>(pub Arc<T>);
                    impl<T: EvalBridge> tonic::server::UnaryService<super::GetEnvRequest>
                    for GetEnvSvc<T> {
                        type Response = super::GetEnvResponse;
                        type Future = BoxFuture<
                            tonic::Response<Self::Response>,
                            tonic::Status,
                        >;
                        fn call(
                            &mut self,
                            request: tonic::Request<super::GetEnvRequest>,
                        ) -> Self::Future {
                            let inner = Arc::clone(&self.0);
                            let fut = async move {
                                <T as EvalBridge>::get_env(&inner, request).await
                            };
                            Box::pin(fut)
                        }
                    }
                    let accept_compression_encodings = self.accept_compression_encodings;
                    let send_compression_encodings = self.send_compression_encodings;
                    let max_decoding_message_size = self.max_decoding_message_size;
                    let max_encoding_message_size = self.max_encoding_message_size;
                    let inner = self.inner.clone();
                    let fut = async move {
                        let method = GetEnvSvc(inner);
                        let codec = tonic_prost::ProstCodec::default();
                        let mut grpc = tonic::server::Grpc::new(codec)
                            .apply_compression_config(
                                accept_compression_encodings,
                                send_compression_encodings,
                            )
                            .apply_max_message_size_config(
                                max_decoding_message_size,
                                max_encoding_message_size,
                            );
                        let res = grpc.unary(method, req).await;
                        Ok(res)
                    };
                    Box::pin(fut)
                }
                "/quenix.eval.v1.EvalBridge/ImportPath" => {
                    #[allow(non_camel_case_types)]
                    struct ImportPathSvc<T: EvalBridge>(pub Arc<T>);
                    impl<
                        T: EvalBridge,
                    > tonic::server::UnaryService<super::ImportPathRequest>
                    for ImportPathSvc<T> {
                        type Response = super::super::super::common::v1::StorePathInfo;
                        type Future = BoxFuture<
                            tonic::Response<Self::Response>,
                            tonic::Status,
                        >;
                        fn call(
                            &mut self,
                            request: tonic::Request<super::ImportPathRequest>,
                        ) -> Self::Future {
                            let inner = Arc::clone(&self.0);
                            let fut = async move {
                                <T as EvalBridge>::import_path(&inner, request).await
                            };
                            Box::pin(fut)
                        }
                    }
                    let accept_compression_encodings = self.accept_compression_encodings;
                    let send_compression_encodings = self.send_compression_encodings;
                    let max_decoding_message_size = self.max_decoding_message_size;
                    let max_encoding_message_size = self.max_encoding_message_size;
                    let inner = self.inner.clone();
                    let fut = async move {
                        let method = ImportPathSvc(inner);
                        let codec = tonic_prost::ProstCodec::default();
                        let mut grpc = tonic::server::Grpc::new(codec)
                            .apply_compression_config(
                                accept_compression_encodings,
                                send_compression_encodings,
                            )
                            .apply_max_message_size_config(
                                max_decoding_message_size,
                                max_encoding_message_size,
                            );
                        let res = grpc.unary(method, req).await;
                        Ok(res)
                    };
                    Box::pin(fut)
                }
                "/quenix.eval.v1.EvalBridge/WriteTextToStore" => {
                    #[allow(non_camel_case_types)]
                    struct WriteTextToStoreSvc<T: EvalBridge>(pub Arc<T>);
                    impl<
                        T: EvalBridge,
                    > tonic::server::UnaryService<super::WriteTextToStoreRequest>
                    for WriteTextToStoreSvc<T> {
                        type Response = super::super::super::common::v1::StorePathInfo;
                        type Future = BoxFuture<
                            tonic::Response<Self::Response>,
                            tonic::Status,
                        >;
                        fn call(
                            &mut self,
                            request: tonic::Request<super::WriteTextToStoreRequest>,
                        ) -> Self::Future {
                            let inner = Arc::clone(&self.0);
                            let fut = async move {
                                <T as EvalBridge>::write_text_to_store(&inner, request)
                                    .await
                            };
                            Box::pin(fut)
                        }
                    }
                    let accept_compression_encodings = self.accept_compression_encodings;
                    let send_compression_encodings = self.send_compression_encodings;
                    let max_decoding_message_size = self.max_decoding_message_size;
                    let max_encoding_message_size = self.max_encoding_message_size;
                    let inner = self.inner.clone();
                    let fut = async move {
                        let method = WriteTextToStoreSvc(inner);
                        let codec = tonic_prost::ProstCodec::default();
                        let mut grpc = tonic::server::Grpc::new(codec)
                            .apply_compression_config(
                                accept_compression_encodings,
                                send_compression_encodings,
                            )
                            .apply_max_message_size_config(
                                max_decoding_message_size,
                                max_encoding_message_size,
                            );
                        let res = grpc.unary(method, req).await;
                        Ok(res)
                    };
                    Box::pin(fut)
                }
                "/quenix.eval.v1.EvalBridge/IngestFilteredPath" => {
                    #[allow(non_camel_case_types)]
                    struct IngestFilteredPathSvc<T: EvalBridge>(pub Arc<T>);
                    impl<
                        T: EvalBridge,
                    > tonic::server::StreamingService<super::FilteredIngestClientMessage>
                    for IngestFilteredPathSvc<T> {
                        type Response = super::FilteredIngestServerMessage;
                        type ResponseStream = T::IngestFilteredPathStream;
                        type Future = BoxFuture<
                            tonic::Response<Self::ResponseStream>,
                            tonic::Status,
                        >;
                        fn call(
                            &mut self,
                            request: tonic::Request<
                                tonic::Streaming<super::FilteredIngestClientMessage>,
                            >,
                        ) -> Self::Future {
                            let inner = Arc::clone(&self.0);
                            let fut = async move {
                                <T as EvalBridge>::ingest_filtered_path(&inner, request)
                                    .await
                            };
                            Box::pin(fut)
                        }
                    }
                    let accept_compression_encodings = self.accept_compression_encodings;
                    let send_compression_encodings = self.send_compression_encodings;
                    let max_decoding_message_size = self.max_decoding_message_size;
                    let max_encoding_message_size = self.max_encoding_message_size;
                    let inner = self.inner.clone();
                    let fut = async move {
                        let method = IngestFilteredPathSvc(inner);
                        let codec = tonic_prost::ProstCodec::default();
                        let mut grpc = tonic::server::Grpc::new(codec)
                            .apply_compression_config(
                                accept_compression_encodings,
                                send_compression_encodings,
                            )
                            .apply_max_message_size_config(
                                max_decoding_message_size,
                                max_encoding_message_size,
                            );
                        let res = grpc.streaming(method, req).await;
                        Ok(res)
                    };
                    Box::pin(fut)
                }
                "/quenix.eval.v1.EvalBridge/FetchSource" => {
                    #[allow(non_camel_case_types)]
                    struct FetchSourceSvc<T: EvalBridge>(pub Arc<T>);
                    impl<
                        T: EvalBridge,
                    > tonic::server::UnaryService<super::FetchSourceRequest>
                    for FetchSourceSvc<T> {
                        type Response = super::FetchSourceResponse;
                        type Future = BoxFuture<
                            tonic::Response<Self::Response>,
                            tonic::Status,
                        >;
                        fn call(
                            &mut self,
                            request: tonic::Request<super::FetchSourceRequest>,
                        ) -> Self::Future {
                            let inner = Arc::clone(&self.0);
                            let fut = async move {
                                <T as EvalBridge>::fetch_source(&inner, request).await
                            };
                            Box::pin(fut)
                        }
                    }
                    let accept_compression_encodings = self.accept_compression_encodings;
                    let send_compression_encodings = self.send_compression_encodings;
                    let max_decoding_message_size = self.max_decoding_message_size;
                    let max_encoding_message_size = self.max_encoding_message_size;
                    let inner = self.inner.clone();
                    let fut = async move {
                        let method = FetchSourceSvc(inner);
                        let codec = tonic_prost::ProstCodec::default();
                        let mut grpc = tonic::server::Grpc::new(codec)
                            .apply_compression_config(
                                accept_compression_encodings,
                                send_compression_encodings,
                            )
                            .apply_max_message_size_config(
                                max_decoding_message_size,
                                max_encoding_message_size,
                            );
                        let res = grpc.unary(method, req).await;
                        Ok(res)
                    };
                    Box::pin(fut)
                }
                "/quenix.eval.v1.EvalBridge/RegisterDerivation" => {
                    #[allow(non_camel_case_types)]
                    struct RegisterDerivationSvc<T: EvalBridge>(pub Arc<T>);
                    impl<
                        T: EvalBridge,
                    > tonic::server::UnaryService<super::RegisterDerivationRequest>
                    for RegisterDerivationSvc<T> {
                        type Response = super::RegisterDerivationResponse;
                        type Future = BoxFuture<
                            tonic::Response<Self::Response>,
                            tonic::Status,
                        >;
                        fn call(
                            &mut self,
                            request: tonic::Request<super::RegisterDerivationRequest>,
                        ) -> Self::Future {
                            let inner = Arc::clone(&self.0);
                            let fut = async move {
                                <T as EvalBridge>::register_derivation(&inner, request)
                                    .await
                            };
                            Box::pin(fut)
                        }
                    }
                    let accept_compression_encodings = self.accept_compression_encodings;
                    let send_compression_encodings = self.send_compression_encodings;
                    let max_decoding_message_size = self.max_decoding_message_size;
                    let max_encoding_message_size = self.max_encoding_message_size;
                    let inner = self.inner.clone();
                    let fut = async move {
                        let method = RegisterDerivationSvc(inner);
                        let codec = tonic_prost::ProstCodec::default();
                        let mut grpc = tonic::server::Grpc::new(codec)
                            .apply_compression_config(
                                accept_compression_encodings,
                                send_compression_encodings,
                            )
                            .apply_max_message_size_config(
                                max_decoding_message_size,
                                max_encoding_message_size,
                            );
                        let res = grpc.unary(method, req).await;
                        Ok(res)
                    };
                    Box::pin(fut)
                }
                "/quenix.eval.v1.EvalBridge/RealizeStorePaths" => {
                    #[allow(non_camel_case_types)]
                    struct RealizeStorePathsSvc<T: EvalBridge>(pub Arc<T>);
                    impl<
                        T: EvalBridge,
                    > tonic::server::ServerStreamingService<
                        super::RealizeStorePathsRequest,
                    > for RealizeStorePathsSvc<T> {
                        type Response = super::RealizeUpdate;
                        type ResponseStream = T::RealizeStorePathsStream;
                        type Future = BoxFuture<
                            tonic::Response<Self::ResponseStream>,
                            tonic::Status,
                        >;
                        fn call(
                            &mut self,
                            request: tonic::Request<super::RealizeStorePathsRequest>,
                        ) -> Self::Future {
                            let inner = Arc::clone(&self.0);
                            let fut = async move {
                                <T as EvalBridge>::realize_store_paths(&inner, request)
                                    .await
                            };
                            Box::pin(fut)
                        }
                    }
                    let accept_compression_encodings = self.accept_compression_encodings;
                    let send_compression_encodings = self.send_compression_encodings;
                    let max_decoding_message_size = self.max_decoding_message_size;
                    let max_encoding_message_size = self.max_encoding_message_size;
                    let inner = self.inner.clone();
                    let fut = async move {
                        let method = RealizeStorePathsSvc(inner);
                        let codec = tonic_prost::ProstCodec::default();
                        let mut grpc = tonic::server::Grpc::new(codec)
                            .apply_compression_config(
                                accept_compression_encodings,
                                send_compression_encodings,
                            )
                            .apply_max_message_size_config(
                                max_decoding_message_size,
                                max_encoding_message_size,
                            );
                        let res = grpc.server_streaming(method, req).await;
                        Ok(res)
                    };
                    Box::pin(fut)
                }
                "/quenix.eval.v1.EvalBridge/EmitWarning" => {
                    #[allow(non_camel_case_types)]
                    struct EmitWarningSvc<T: EvalBridge>(pub Arc<T>);
                    impl<
                        T: EvalBridge,
                    > tonic::server::UnaryService<super::EmitWarningRequest>
                    for EmitWarningSvc<T> {
                        type Response = super::EmitWarningResponse;
                        type Future = BoxFuture<
                            tonic::Response<Self::Response>,
                            tonic::Status,
                        >;
                        fn call(
                            &mut self,
                            request: tonic::Request<super::EmitWarningRequest>,
                        ) -> Self::Future {
                            let inner = Arc::clone(&self.0);
                            let fut = async move {
                                <T as EvalBridge>::emit_warning(&inner, request).await
                            };
                            Box::pin(fut)
                        }
                    }
                    let accept_compression_encodings = self.accept_compression_encodings;
                    let send_compression_encodings = self.send_compression_encodings;
                    let max_decoding_message_size = self.max_decoding_message_size;
                    let max_encoding_message_size = self.max_encoding_message_size;
                    let inner = self.inner.clone();
                    let fut = async move {
                        let method = EmitWarningSvc(inner);
                        let codec = tonic_prost::ProstCodec::default();
                        let mut grpc = tonic::server::Grpc::new(codec)
                            .apply_compression_config(
                                accept_compression_encodings,
                                send_compression_encodings,
                            )
                            .apply_max_message_size_config(
                                max_decoding_message_size,
                                max_encoding_message_size,
                            );
                        let res = grpc.unary(method, req).await;
                        Ok(res)
                    };
                    Box::pin(fut)
                }
                _ => {
                    Box::pin(async move {
                        let mut response = http::Response::new(
                            tonic::body::Body::default(),
                        );
                        let headers = response.headers_mut();
                        headers
                            .insert(
                                tonic::Status::GRPC_STATUS,
                                (tonic::Code::Unimplemented as i32).into(),
                            );
                        headers
                            .insert(
                                http::header::CONTENT_TYPE,
                                tonic::metadata::GRPC_CONTENT_TYPE,
                            );
                        Ok(response)
                    })
                }
            }
        }
    }
    impl<T> Clone for EvalBridgeServer<T> {
        fn clone(&self) -> Self {
            let inner = self.inner.clone();
            Self {
                inner,
                accept_compression_encodings: self.accept_compression_encodings,
                send_compression_encodings: self.send_compression_encodings,
                max_decoding_message_size: self.max_decoding_message_size,
                max_encoding_message_size: self.max_encoding_message_size,
            }
        }
    }
    /// Generated gRPC service name
    pub const SERVICE_NAME: &str = "quenix.eval.v1.EvalBridge";
    impl<T> tonic::server::NamedService for EvalBridgeServer<T> {
        const NAME: &'static str = SERVICE_NAME;
    }
}
