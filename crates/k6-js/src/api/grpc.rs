use std::any::Any;
use std::collections::HashMap;
use std::future::Future;
use std::marker::PhantomData;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use anyhow::Result;
use rquickjs::{Ctx, Function, IntoJs, Object, Value};

use k6_core::metrics::BuiltinMetrics;

use crate::host_block::HostBlock;
use crate::vu_sched::{HostOp, OpDone, YielderPtr};

/// gRPC response data that converts directly into a native JS object via `IntoJs`.
struct JsGrpcResponse {
    status: i32,
    message: Option<serde_json::Value>,
    error: Option<String>,
}

#[derive(Debug, Clone)]
struct ProstCodec<T, U> {
    _pd: PhantomData<(T, U)>,
}

impl<T, U> Default for ProstCodec<T, U> {
    fn default() -> Self {
        Self { _pd: PhantomData }
    }
}

impl<T, U> tonic::codec::Codec for ProstCodec<T, U>
where
    T: prost::Message + Send + 'static,
    U: prost::Message + Default + Send + 'static,
{
    type Encode = T;
    type Decode = U;
    type Encoder = ProstEncoder<T>;
    type Decoder = ProstDecoder<U>;

    fn encoder(&mut self) -> Self::Encoder {
        ProstEncoder { _pd: PhantomData }
    }

    fn decoder(&mut self) -> Self::Decoder {
        ProstDecoder { _pd: PhantomData }
    }
}

#[derive(Debug, Clone)]
struct ProstEncoder<T> {
    _pd: PhantomData<T>,
}

impl<T> tonic::codec::Encoder for ProstEncoder<T>
where
    T: prost::Message,
{
    type Item = T;
    type Error = tonic::Status;

    fn encode(
        &mut self,
        item: Self::Item,
        dst: &mut tonic::codec::EncodeBuf<'_>,
    ) -> Result<(), Self::Error> {
        item.encode(dst)
            .map_err(|err| tonic::Status::internal(err.to_string()))
    }
}

#[derive(Debug, Clone)]
struct ProstDecoder<U> {
    _pd: PhantomData<U>,
}

impl<U> tonic::codec::Decoder for ProstDecoder<U>
where
    U: prost::Message + Default,
{
    type Item = U;
    type Error = tonic::Status;

    fn decode(
        &mut self,
        src: &mut tonic::codec::DecodeBuf<'_>,
    ) -> Result<Option<Self::Item>, Self::Error> {
        prost::Message::decode(src)
            .map(Some)
            .map_err(|err| tonic::Status::internal(err.to_string()))
    }
}

impl<'js> IntoJs<'js> for JsGrpcResponse {
    fn into_js(self, ctx: &Ctx<'js>) -> rquickjs::Result<Value<'js>> {
        let obj = Object::new(ctx.clone())?;
        obj.set("status", self.status)?;

        match self.message {
            Some(msg) => obj.set("message", serde_json_to_js(ctx, &msg)?)?,
            None => obj.set("message", Value::new_null(ctx.clone()))?,
        }

        if let Some(err) = self.error {
            obj.set("error", err)?;
        }

        let empty = Object::new(ctx.clone())?;
        let empty2 = Object::new(ctx.clone())?;
        obj.set("headers", empty)?;
        obj.set("trailers", empty2)?;

        Ok(obj.into_value())
    }
}

/// Convert a serde_json::Value into a native rquickjs Value without JSON string round-trip.
fn serde_json_to_js<'js>(ctx: &Ctx<'js>, val: &serde_json::Value) -> rquickjs::Result<Value<'js>> {
    match val {
        serde_json::Value::Null => Ok(Value::new_null(ctx.clone())),
        serde_json::Value::Bool(b) => Ok(Value::new_bool(ctx.clone(), *b)),
        serde_json::Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                Ok(Value::new_int(ctx.clone(), i as i32))
            } else {
                Ok(Value::new_float(ctx.clone(), n.as_f64().unwrap_or(0.0)))
            }
        }
        serde_json::Value::String(s) => {
            let js_str = rquickjs::String::from_str(ctx.clone(), s)?;
            Ok(js_str.into_value())
        }
        serde_json::Value::Array(arr) => {
            let js_arr = rquickjs::Array::new(ctx.clone())?;
            for (i, item) in arr.iter().enumerate() {
                js_arr.set(i, serde_json_to_js(ctx, item)?)?;
            }
            Ok(js_arr.into_value())
        }
        serde_json::Value::Object(map) => {
            let js_obj = Object::new(ctx.clone())?;
            for (k, v) in map {
                js_obj.set(&**k, serde_json_to_js(ctx, v)?)?;
            }
            Ok(js_obj.into_value())
        }
    }
}

/// Register the gRPC module matching k6/net/grpc API.
///
/// Provides:
/// - `grpc.Client()` constructor
/// - `client.connect(address, params)` — connect to gRPC server
/// - `client.invoke(method, request, params)` — unary RPC call
/// - `client.close()` — close connection
///
/// Also provides status codes: `grpc.StatusOK`, `grpc.StatusCancelled`, etc.
pub fn register(
    ctx: &Ctx<'_>,
    block: impl Into<HostBlock>,
    metrics: Option<BuiltinMetrics>,
) -> Result<()> {
    let block = block.into();
    let connections: Arc<Mutex<HashMap<String, GrpcConnection>>> =
        Arc::new(Mutex::new(HashMap::new()));

    // __grpc_connect(address, params_json) → connection_id
    {
        let block = block.clone();
        let conns = Arc::clone(&connections);
        ctx.globals().set(
            "__grpc_connect",
            Function::new(
                ctx.clone(),
                move |ctx: Ctx<'_>,
                      address: String,
                      params_json: String|
                      -> rquickjs::Result<String> {
                    let conns = Arc::clone(&conns);

                    let result =
                        block.run(&ctx, grpc_connect_impl(&address, &params_json, conns))?;

                    match result {
                        Ok(id) => Ok(id),
                        Err(e) => Err(rquickjs::Error::new_from_js_message(
                            "string",
                            "string",
                            &e.to_string(),
                        )),
                    }
                },
            )?,
        )?;
    }

    // __grpc_invoke(conn_id, method, request_json, metadata_json) → native JS object
    {
        let block = block.clone();
        let m = metrics.clone();
        let conns = Arc::clone(&connections);
        ctx.globals().set(
            "__grpc_invoke",
            Function::new(
                ctx.clone(),
                move |ctx: Ctx<'_>,
                      conn_id: String,
                      method: String,
                      request_json: String,
                      metadata_json: String|
                      -> rquickjs::Result<JsGrpcResponse> {
                    let conns = Arc::clone(&conns);
                    let m = m.clone();

                    let result = block.run(&ctx, async {
                        grpc_invoke_impl(
                            &conn_id,
                            &method,
                            &request_json,
                            &metadata_json,
                            conns,
                            m.as_ref(),
                        )
                        .await
                    })?;

                    match result {
                        Ok(resp) => Ok(resp),
                        Err(e) => Err(rquickjs::Error::new_from_js_message(
                            "string",
                            "string",
                            &e.to_string(),
                        )),
                    }
                },
            )?,
        )?;
    }

    // __grpc_close(conn_id)
    {
        let conns = Arc::clone(&connections);
        ctx.globals().set(
            "__grpc_close",
            Function::new(
                ctx.clone(),
                move |conn_id: String| -> rquickjs::Result<()> {
                    let mut map = conns.lock().unwrap();
                    map.remove(&conn_id);
                    Ok(())
                },
            )?,
        )?;
    }

    // Register the JS shim with gRPC status codes and Client constructor
    crate::builtin::LazyApi {
        globals: &["grpc"],
        scripts: &[("k6/grpc", include_str!("grpc_shim.js"))],
    }
    .register(ctx)?;

    Ok(())
}

struct GrpcConnection {
    _endpoint: String,
    channel: tonic::transport::Channel,
    metadata: HashMap<String, String>,
}

/// Yielding grpc for the coroutine VU. grpc is unary (connect + invoke + close —
/// no recv loop), so both `__grpc_connect` and `__grpc_invoke` are one-op→one-
/// result: they YIELD via the generic `HostOp::Streaming` (the future carries its
/// own connect/invoke work). `run_op` never grows a registry param — the future
/// captures the sibling `Arc<Mutex>` connection map (NOT `VuShared`). grpc metrics
/// are recorded inside the invoke future (Context-free) — a small, documented I1
/// relaxation vs http/ws which record coroutine-side; foldable at #6.
pub(crate) fn register_yielding_grpc(
    ctx: &Ctx<'_>,
    yp: YielderPtr,
    metrics: Option<BuiltinMetrics>,
) -> Result<()> {
    // Per-VU sibling connection registry (Arc<Mutex> is Send — no unsafe needed).
    let conns: Arc<Mutex<HashMap<String, GrpcConnection>>> = Arc::new(Mutex::new(HashMap::new()));

    {
        let conns = Arc::clone(&conns);
        ctx.globals().set(
            "__grpc_connect",
            Function::new(
                ctx.clone(),
                move |address: String, params_json: String| -> rquickjs::Result<String> {
                    let conns = Arc::clone(&conns);
                    let fut: Pin<Box<dyn Future<Output = Box<dyn Any>>>> = Box::pin(async move {
                        Box::new(grpc_connect_impl(&address, &params_json, conns).await)
                            as Box<dyn Any>
                    });
                    let res = match yp.await_one(HostOp::Streaming(fut)) {
                        OpDone::Stream(b) => *b.downcast::<Result<String>>().expect("grpc connect"),
                        _ => unreachable!("grpc connect must resolve as Stream"),
                    };
                    res.map_err(|e| {
                        rquickjs::Error::new_from_js_message("string", "string", &e.to_string())
                    })
                },
            )?,
        )?;
    }

    {
        let conns = Arc::clone(&conns);
        ctx.globals().set(
            "__grpc_invoke",
            Function::new(
                ctx.clone(),
                move |conn_id: String,
                      method: String,
                      request_json: String,
                      metadata_json: String|
                      -> rquickjs::Result<JsGrpcResponse> {
                    let conns = Arc::clone(&conns);
                    let m = metrics.clone();
                    let fut: Pin<Box<dyn Future<Output = Box<dyn Any>>>> = Box::pin(async move {
                        Box::new(
                            grpc_invoke_impl(
                                &conn_id,
                                &method,
                                &request_json,
                                &metadata_json,
                                conns,
                                m.as_ref(),
                            )
                            .await,
                        ) as Box<dyn Any>
                    });
                    let res = match yp.await_one(HostOp::Streaming(fut)) {
                        OpDone::Stream(b) => {
                            *b.downcast::<Result<JsGrpcResponse>>().expect("grpc invoke")
                        }
                        _ => unreachable!("grpc invoke must resolve as Stream"),
                    };
                    res.map_err(|e| {
                        rquickjs::Error::new_from_js_message("string", "string", &e.to_string())
                    })
                },
            )?,
        )?;
    }

    {
        let conns = Arc::clone(&conns);
        ctx.globals().set(
            "__grpc_close",
            Function::new(ctx.clone(), move |conn_id: String| {
                conns.lock().unwrap().remove(&conn_id);
            })?,
        )?;
    }

    crate::builtin::LazyApi {
        globals: &["grpc"],
        scripts: &[("k6/grpc", include_str!("grpc_shim.js"))],
    }
    .register(ctx)?;
    Ok(())
}

async fn grpc_connect_impl(
    address: &str,
    params_json: &str,
    connections: Arc<Mutex<HashMap<String, GrpcConnection>>>,
) -> Result<String> {
    let params: serde_json::Value = serde_json::from_str(params_json).unwrap_or_default();

    // Normalize address — add http:// if no scheme
    let endpoint = if address.contains("://") {
        address.to_string()
    } else {
        // Check if plaintext (default for non-TLS)
        let plaintext = params
            .get("plaintext")
            .and_then(|v| v.as_bool())
            .unwrap_or(true);
        if plaintext {
            format!("http://{address}")
        } else {
            format!("https://{address}")
        }
    };

    let channel = tonic::transport::Endpoint::from_shared(endpoint.clone())?
        .connect()
        .await?;

    // Extract metadata from params
    let mut metadata = HashMap::new();
    if let Some(meta) = params.get("metadata").and_then(|v| v.as_object()) {
        for (k, v) in meta {
            if let Some(s) = v.as_str() {
                metadata.insert(k.clone(), s.to_string());
            }
        }
    }

    let conn_id = format!("grpc_{}", rand::random::<u64>());

    {
        let mut map = connections.lock().unwrap();
        map.insert(
            conn_id.clone(),
            GrpcConnection {
                _endpoint: endpoint,
                channel,
                metadata,
            },
        );
    }

    Ok(conn_id)
}

async fn grpc_invoke_impl(
    conn_id: &str,
    method: &str,
    request_json: &str,
    metadata_json: &str,
    connections: Arc<Mutex<HashMap<String, GrpcConnection>>>,
    metrics: Option<&BuiltinMetrics>,
) -> Result<JsGrpcResponse> {
    let (channel, default_metadata) = {
        let map = connections.lock().unwrap();
        let conn = map
            .get(conn_id)
            .ok_or_else(|| anyhow::anyhow!("gRPC connection not found: {conn_id}"))?;
        (conn.channel.clone(), conn.metadata.clone())
    };

    let tags: Vec<(String, String)> = vec![("method".to_string(), method.to_string())];
    let start = Instant::now();

    // Parse the method path — should be "/package.Service/Method"
    let method_path = if method.starts_with('/') {
        method.to_string()
    } else {
        format!("/{method}")
    };

    // Build request metadata
    let mut meta = tonic::metadata::MetadataMap::new();
    for (k, v) in &default_metadata {
        if let Ok(val) = v.parse() {
            let _ = meta.insert(
                k.parse::<tonic::metadata::MetadataKey<tonic::metadata::Ascii>>()?,
                val,
            );
        }
    }

    // Parse per-call metadata
    if !metadata_json.is_empty() && metadata_json != "{}" {
        if let Ok(call_meta) = serde_json::from_str::<HashMap<String, String>>(metadata_json) {
            for (k, v) in &call_meta {
                if let Ok(val) = v.parse() {
                    let _ = meta.insert(
                        k.parse::<tonic::metadata::MetadataKey<tonic::metadata::Ascii>>()?,
                        val,
                    );
                }
            }
        }
    }

    // Create a generic gRPC client
    let mut client = tonic::client::Grpc::new(channel);
    client.ready().await?;

    let codec: ProstCodec<prost_types::Value, prost_types::Value> = ProstCodec::default();
    let path: tonic::codegen::http::uri::PathAndQuery = method_path.parse()?;

    // Convert JSON to prost Value
    let request_value = json_to_prost_value(request_json)?;
    let mut req = tonic::Request::new(request_value);
    *req.metadata_mut() = meta;

    let response = client.unary(req, path, codec).await;

    let duration_ms = start.elapsed().as_secs_f64() * 1000.0;

    if let Some(m) = metrics {
        m.record_grpc_request(duration_ms, &tags);
    }

    match response {
        Ok(resp) => {
            let body = resp.into_inner();
            let body_json = prost_value_to_json(&body);

            Ok(JsGrpcResponse {
                status: 0,
                message: Some(body_json),
                error: None,
            })
        }
        Err(status) => Ok(JsGrpcResponse {
            status: status.code() as i32,
            message: None,
            error: Some(status.message().to_string()),
        }),
    }
}

fn json_to_prost_value(json: &str) -> Result<prost_types::Value> {
    let v: serde_json::Value = serde_json::from_str(json)?;
    Ok(serde_to_prost(&v))
}

fn serde_to_prost(v: &serde_json::Value) -> prost_types::Value {
    use prost_types::value::Kind;

    let kind = match v {
        serde_json::Value::Null => Kind::NullValue(0),
        serde_json::Value::Bool(b) => Kind::BoolValue(*b),
        serde_json::Value::Number(n) => Kind::NumberValue(n.as_f64().unwrap_or(0.0)),
        serde_json::Value::String(s) => Kind::StringValue(s.clone()),
        serde_json::Value::Array(arr) => Kind::ListValue(prost_types::ListValue {
            values: arr.iter().map(serde_to_prost).collect(),
        }),
        serde_json::Value::Object(map) => Kind::StructValue(prost_types::Struct {
            fields: map
                .iter()
                .map(|(k, v)| (k.clone(), serde_to_prost(v)))
                .collect(),
        }),
    };

    prost_types::Value { kind: Some(kind) }
}

fn prost_value_to_json(v: &prost_types::Value) -> serde_json::Value {
    use prost_types::value::Kind;

    match &v.kind {
        Some(Kind::NullValue(_)) => serde_json::Value::Null,
        Some(Kind::BoolValue(b)) => serde_json::Value::Bool(*b),
        Some(Kind::NumberValue(n)) => serde_json::json!(*n),
        Some(Kind::StringValue(s)) => serde_json::Value::String(s.clone()),
        Some(Kind::ListValue(list)) => {
            serde_json::Value::Array(list.values.iter().map(prost_value_to_json).collect())
        }
        Some(Kind::StructValue(s)) => {
            let map: serde_json::Map<String, serde_json::Value> = s
                .fields
                .iter()
                .map(|(k, v)| (k.clone(), prost_value_to_json(v)))
                .collect();
            serde_json::Value::Object(map)
        }
        None => serde_json::Value::Null,
    }
}

#[cfg(test)]
mod tests {
    use k6_core::metrics::BuiltinMetrics;

    #[test]
    fn grpc_metrics_recorded() {
        let metrics = BuiltinMetrics::new();
        let tags = vec![("method".to_string(), "/test.Svc/Call".to_string())];

        metrics.record_grpc_request(50.0, &tags);
        metrics.record_grpc_request(75.0, &tags);

        assert_eq!(metrics.registry.counter_get("grpc_reqs"), 2.0);

        let stats = metrics.registry.trend_stats("grpc_req_duration").unwrap();
        assert_eq!(stats.count, 2);
        assert!((stats.avg - 62.5).abs() < 0.1);
    }

    #[test]
    fn json_to_prost_roundtrip() {
        use super::{json_to_prost_value, prost_value_to_json};

        let json_str = r#"{"name":"test","count":42,"active":true,"tags":["a","b"]}"#;
        let prost = json_to_prost_value(json_str).unwrap();
        let back = prost_value_to_json(&prost);

        let original: serde_json::Value = serde_json::from_str(json_str).unwrap();
        assert_eq!(back["name"], original["name"]);
        assert_eq!(back["active"], original["active"]);
        assert_eq!(back["tags"], original["tags"]);
    }
}
