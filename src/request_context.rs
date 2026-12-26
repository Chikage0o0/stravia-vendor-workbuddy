use std::{collections::BTreeMap, fmt::Write as _};

use opentelemetry::{
    Context,
    propagation::{Extractor, Injector, TextMapPropagator},
    trace::{SpanContext, SpanId, TraceContextExt, TraceFlags, TraceState},
};
use opentelemetry_propagator_b3::{B3Encoding, Propagator as B3Propagator};
use opentelemetry_sdk::{
    propagation::TraceContextPropagator,
    trace::{IdGenerator, RandomIdGenerator},
};
use serde_json::Value;
use sha2::{Digest, Sha256};
use stravia_vendor_sdk::{GuestHost, LogLevel, ProviderSnapshot};

/// 用户运行的 root 与父上下文由宿主提供；模型 span 跨内部重试，HTTP span 每次新建。
pub(crate) struct RequestContext<'a> {
    root_request_id: String,
    conversation_request_id: String,
    conversation_id: Option<String>,
    acp_connection_id: Option<&'a str>,
    model_span: SpanContext,
    parent_span_id: Option<SpanId>,
}

impl<'a> RequestContext<'a> {
    pub(crate) fn new(host: &GuestHost, provider: &'a ProviderSnapshot) -> Self {
        let metadata = &provider.operation_metadata;
        let root_request_id = mapped_host_id(host, metadata, "root_request_id")
            .map(|id| id.simple().to_string())
            .unwrap_or_else(|| {
                host.log(
                    LogLevel::Warn,
                    "WorkBuddy host root_request_id is unavailable; using an inference-scoped root",
                );
                new_request_id()
            });
        let parent_context = TraceContextPropagator::new().extract(&MetadataCarrier(metadata));
        let parent = parent_context.span().span_context().clone();
        let ids = RandomIdGenerator::default();
        let (trace_id, flags, state, parent_span_id) = if parent.is_valid() {
            (
                parent.trace_id(),
                parent.trace_flags(),
                parent.trace_state().clone(),
                Some(parent.span_id()),
            )
        } else {
            host.log(
                LogLevel::Warn,
                "WorkBuddy host trace context is unavailable or invalid; starting an inference-scoped non-recording trace",
            );
            (
                ids.new_trace_id(),
                TraceFlags::NOT_SAMPLED,
                TraceState::default(),
                None,
            )
        };
        let acp_connection_id = metadata_header(host, metadata, "acp_connection_id");
        if acp_connection_id.is_none() {
            host.log(
                LogLevel::Info,
                "WorkBuddy direct inference has no ACP connection; acp-connection-id omitted",
            );
        }
        Self {
            root_request_id,
            conversation_request_id: new_request_id(),
            conversation_id: conversation_id(host, metadata),
            acp_connection_id,
            model_span: SpanContext::new(trace_id, ids.new_span_id(), flags, false, state),
            parent_span_id,
        }
    }

    pub(crate) fn apply(&self, headers: &mut Vec<(String, String)>) {
        let message_id = new_request_id();
        headers.push(("x-request-id".into(), message_id.clone()));
        headers.push(("x-conversation-message-id".into(), message_id));
        headers.push(("x-root-request-id".into(), self.root_request_id.to_string()));
        headers.push((
            "x-conversation-request-id".into(),
            self.conversation_request_id.clone(),
        ));
        if let Some(conversation_id) = self.conversation_id.as_deref() {
            headers.push(("x-conversation-id".into(), conversation_id.to_owned()));
            let mut baggage = String::with_capacity(
                64 + conversation_id.len() + self.conversation_request_id.len(),
            );
            baggage.push_str("codebuddy.session_id=");
            baggage.push_str(conversation_id);
            baggage.push_str(",codebuddy.conversation_request_id=");
            baggage.push_str(&self.conversation_request_id);
            headers.push(("baggage".into(), baggage));
        }
        if let Some(connection_id) = self.acp_connection_id {
            headers.push(("acp-connection-id".into(), connection_id.to_owned()));
        }
        headers.push(("x-trace-id".into(), self.model_span.trace_id().to_string()));
        let model_context = Context::new().with_remote_span_context(self.model_span.clone());
        B3Propagator::with_encoding(B3Encoding::SingleAndMultiHeader)
            .inject_context(&model_context, &mut HeaderCarrier(headers));
        // OTel 标准不注入 B3 parent；WorkBuddy 的模型请求扩展仍使用这两个字段。
        if let Some(parent) = self.parent_span_id {
            headers.push(("x-b3-parentspanid".into(), parent.to_string()));
            if let Some((_, b3)) = headers.iter_mut().find(|(key, _)| key == "b3") {
                write!(b3, "-{parent}").expect("String formatting cannot fail");
            }
        }
        // W3C 表示本次 HTTP 子 span；B3 保留跨内部重试的模型 span。
        let http_span = SpanContext::new(
            self.model_span.trace_id(),
            RandomIdGenerator::default().new_span_id(),
            self.model_span.trace_flags(),
            false,
            self.model_span.trace_state().clone(),
        );
        let http_context = Context::new().with_remote_span_context(http_span);
        TraceContextPropagator::new().inject_context(&http_context, &mut HeaderCarrier(headers));
    }
}

fn new_request_id() -> String {
    uuid::Uuid::now_v7().simple().to_string()
}

fn conversation_id(host: &GuestHost, metadata: &BTreeMap<String, Value>) -> Option<String> {
    // 老宿主和首条轨迹保持原映射；切换后不回退到可能属于旧轨迹的亲和键。
    let epoch = match metadata.get("trajectory_epoch") {
        Some(value) => value.as_u64()?,
        None => 0,
    };
    let key = if epoch == 0 {
        "session_affinity"
    } else {
        "execution_session_id"
    };
    mapped_host_id(host, metadata, key).map(|id| id.hyphenated().to_string())
}

fn mapped_host_id(
    host: &GuestHost,
    metadata: &BTreeMap<String, Value>,
    key: &str,
) -> Option<uuid::Uuid> {
    let value = metadata.get(key)?;
    let Some(source) = value.as_str().filter(|value| !value.is_empty()) else {
        host.log(
            LogLevel::Warn,
            &format!("WorkBuddy invalid host identifier `{key}` omitted"),
        );
        return None;
    };
    // 此映射是跨重载的身份契约：完整 UTF-8 输入、命名域和 UUID 位布局均不能随意改变。
    // 只匹配官方 UUIDv7 的位格式；摘要不表示真实时间，也不用于认证或密钥转换。
    let mut hash = Sha256::new();
    hash.update(b"stravia-workbuddy-id-v1\0");
    hash.update(source.as_bytes());
    let digest = hash.finalize();
    let mut bytes = [0; 16];
    bytes.copy_from_slice(&digest[..16]);
    Some(
        uuid::Builder::from_bytes(bytes)
            .with_variant(uuid::Variant::RFC4122)
            .with_version(uuid::Version::SortRand)
            .into_uuid(),
    )
}

fn metadata_header<'a>(
    host: &GuestHost,
    metadata: &'a BTreeMap<String, Value>,
    key: &str,
) -> Option<&'a str> {
    let value = metadata.get(key)?;
    if let Some(value) = value.as_str().filter(|value| {
        !value.is_empty() && value.bytes().all(|byte| (0x21..=0x7e).contains(&byte))
    }) {
        return Some(value);
    }
    host.log(
        LogLevel::Warn,
        &format!("WorkBuddy unsafe host metadata `{key}` omitted"),
    );
    None
}

struct MetadataCarrier<'a>(&'a BTreeMap<String, Value>);

impl Extractor for MetadataCarrier<'_> {
    fn get(&self, key: &str) -> Option<&str> {
        self.0.get(key).and_then(Value::as_str)
    }

    fn keys(&self) -> Vec<&str> {
        self.0.keys().map(String::as_str).collect()
    }
}

struct HeaderCarrier<'a>(&'a mut Vec<(String, String)>);

impl Injector for HeaderCarrier<'_> {
    fn set(&mut self, key: &str, value: String) {
        if key != "tracestate" || !value.is_empty() {
            self.0.push((key.to_owned(), value));
        }
    }
}

#[test]
fn conversation_tracks_host_execution_without_exposing_its_uuid() {
    use serde_json::json;
    let host = GuestHost::new();
    let mut metadata = BTreeMap::from([
        (
            "session_affinity".into(),
            json!("0123456789abcdef".repeat(4)),
        ),
        (
            "execution_session_id".into(),
            json!("00000000-0000-4000-8000-000000000001"),
        ),
    ]);
    let legacy = Some("16e7ce41-5946-7f64-a10a-02d18223460e");
    assert_eq!(conversation_id(&host, &metadata).as_deref(), legacy);
    metadata.insert("trajectory_epoch".into(), json!(0));
    assert_eq!(conversation_id(&host, &metadata).as_deref(), legacy);
    metadata.insert("trajectory_epoch".into(), json!(1));
    let branch = conversation_id(&host, &metadata).unwrap();
    assert_eq!(branch, "66c70107-39e6-775b-bcae-9313ccda97e1");
    metadata.remove("session_affinity");
    assert_eq!(conversation_id(&host, &metadata), Some(branch.clone()));
    metadata.insert("trajectory_epoch".into(), json!(2));
    metadata.insert(
        "execution_session_id".into(),
        json!("00000000-0000-4000-8000-000000000002"),
    );
    assert_ne!(conversation_id(&host, &metadata).unwrap(), branch);
    metadata.insert("session_affinity".into(), json!("old"));
    metadata.remove("execution_session_id");
    assert_eq!(conversation_id(&host, &metadata), None);
    metadata.insert("trajectory_epoch".into(), json!("invalid"));
    assert_eq!(conversation_id(&host, &metadata), None);
}
