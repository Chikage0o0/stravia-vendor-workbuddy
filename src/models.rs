use std::collections::{BTreeMap, BTreeSet};

use serde_json::{Value, json};
use stravia_vendor_common::common;
use stravia_vendor_sdk::{
    ConfigValidationResponse, DiscoverRequest, DiscoverResponse, DiscoveredModel, ErrorKind,
    GuestHost, PluginError, ProviderSnapshot, ValidationIssue, read_http_body,
};

use crate::{Region, auth, messages};

const MAX_CONFIG_BODY: usize = 8 * 1024 * 1024;

fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 200
        && !id.chars().any(char::is_whitespace)
        && !id.chars().any(char::is_control)
}

fn image_model(row: &Value) -> bool {
    row.get("tags")
        .and_then(Value::as_array)
        .is_some_and(|tags| {
            tags.iter()
                .any(|tag| matches!(tag.as_str(), Some("text-to-image" | "image-to-image")))
        })
}

fn configured_ids(options: &BTreeMap<String, Value>) -> Result<Vec<&str>, ()> {
    let Some(value) = options.get("model_ids") else {
        return Ok(Vec::new());
    };
    let text = value.as_str().ok_or(())?;
    if text.len() > 16384 {
        return Err(());
    }
    let mut seen = BTreeSet::new();
    let mut ids = Vec::new();
    for id in text.lines().map(str::trim).filter(|id| !id.is_empty()) {
        if !valid_id(id) || !seen.insert(id) {
            return Err(());
        }
        ids.push(id);
    }
    Ok(ids)
}

pub(crate) fn validate(options: &BTreeMap<String, Value>) -> ConfigValidationResponse {
    let mut issues = Vec::new();
    if options
        .keys()
        .any(|key| key != "model_ids" && key != "auto_paid_on_rate_limit")
    {
        issues.push(ValidationIssue {
            field: None,
            code: "unknown_option".into(),
            message: messages::invalid_options(),
        });
    }
    if options
        .get("auto_paid_on_rate_limit")
        .is_some_and(|value| !value.is_boolean())
    {
        issues.push(ValidationIssue {
            field: Some("auto_paid_on_rate_limit".into()),
            code: "invalid_auto_paid_on_rate_limit".into(),
            message: messages::invalid_auto_paid_on_rate_limit(),
        });
    }
    if configured_ids(options).is_err() {
        issues.push(ValidationIssue {
            field: Some("model_ids".into()),
            code: "invalid_model_ids".into(),
            message: messages::invalid_model_ids(),
        });
    }
    ConfigValidationResponse {
        issues,
        proposed_base_url: None,
        normalized_options: None,
        fallback_options: None,
    }
}

pub(crate) fn discover(
    host: &GuestHost,
    provider: &ProviderSnapshot,
    region: Region,
    request: DiscoverRequest,
) -> Result<DiscoverResponse, PluginError> {
    if request.cursor.is_some() {
        return Err(common::plugin_error(
            ErrorKind::Invalid,
            "WorkBuddy model discovery is not paginated",
        ));
    }
    let headers = auth::headers(provider, region)?;
    if !validate(&provider.options).issues.is_empty() {
        return Err(common::plugin_error(
            ErrorKind::Invalid,
            "invalid WorkBuddy model options",
        ));
    }
    if let Some(rows) = provider.operation_metadata.get("static_models") {
        let rows = rows.as_array().ok_or_else(|| {
            common::plugin_error(ErrorKind::Invalid, "static_models must be an array")
        })?;
        return parse_models(rows, "administrator");
    }
    let ids = configured_ids(&provider.options)
        .map_err(|()| common::plugin_error(ErrorKind::Invalid, "invalid model IDs"))?;
    if !ids.is_empty() {
        let rows: Vec<Value> = ids.into_iter().map(|id| json!({"id": id})).collect();
        return parse_models(&rows, "administrator");
    }
    let config = load_config(host, region, headers)?;
    client_catalog(&config)
}

fn load_config(
    host: &GuestHost,
    region: Region,
    headers: Vec<(String, String)>,
) -> Result<Value, PluginError> {
    // 区域入口固定；响应里的 endpoint 不得重写后续请求或扩大网络权限。
    let response = host.http_start(
        auth::net_request(
            "GET",
            format!("{}/v3/config", region.origin()),
            headers,
            Vec::new(),
        ),
        &auth::net_options(),
    )?;
    let status = response.status()?;
    let response_headers = response.headers()?;
    let body = read_http_body(&response, MAX_CONFIG_BODY)?;
    if !(200..300).contains(&status) {
        let mut error = common::upstream_error(status, &response_headers, &body);
        error.message = format!("WorkBuddy model discovery HTTP {status}");
        return Err(error);
    }
    let mut payload: Value = serde_json::from_slice(&body).map_err(|_| {
        common::plugin_error(
            ErrorKind::upstream_unknown(),
            "invalid WorkBuddy model configuration JSON",
        )
    })?;
    if payload
        .get("code")
        .is_some_and(|code| code.as_i64() != Some(0))
    {
        return Err(common::plugin_error(
            ErrorKind::upstream_unknown(),
            "WorkBuddy model configuration returned an error",
        ));
    }
    if let Some(data) = payload
        .as_object_mut()
        .and_then(|object| object.remove("data"))
    {
        Ok(data)
    } else {
        Ok(payload)
    }
}

fn catalog_rows(config: &Value) -> Result<&[Value], PluginError> {
    config
        .get("models")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .ok_or_else(|| {
            common::plugin_error(
                ErrorKind::upstream_unknown(),
                "WorkBuddy configuration has no models array",
            )
        })
}

/// 解析 `ModelRateLimitCap.lines` 中的免费→付费映射。
/// 允许多个实验或免费 `freeId` 共享同一 `paidId`，但拒绝同一 `freeId` 重复
/// 定义或任意 ID 同时充当 `freeId` 与 `paidId`（链式/循环配对）。
fn paid_lines(config: &Value) -> Result<BTreeMap<String, Value>, PluginError> {
    let rows = catalog_rows(config)?;
    let Some(lines) = config
        .pointer("/productFeaturesConfig/ModelRateLimitCap/lines")
        .and_then(Value::as_array)
    else {
        return Ok(BTreeMap::new());
    };
    let mut pairs = BTreeMap::new();
    let mut paid_metadata_cache: BTreeMap<&str, BTreeMap<String, Value>> = BTreeMap::new();
    for line in lines {
        let (Some(free), Some(paid)) = (
            line.get("freeId").and_then(Value::as_str),
            line.get("paidId").and_then(Value::as_str),
        ) else {
            continue;
        };
        let allow = match line.get("allowPaidSwitch") {
            None => false,
            Some(Value::Bool(allow)) => *allow,
            Some(_) => continue,
        };
        if free == paid || !valid_id(free) || !valid_id(paid) {
            continue;
        }
        let find = |id: &str| {
            rows.iter()
                .find(|row| row.get("id").and_then(Value::as_str) == Some(id))
        };
        if find(free).is_none() {
            continue;
        }
        let uncached_paid_row = if paid_metadata_cache.contains_key(paid) {
            None
        } else {
            let Some(paid_row) = find(paid) else {
                continue;
            };
            Some(paid_row)
        };
        // pairs 与 paid_metadata_cache 的键集分别等价于已接受的 freeId 与 paidId 集合；
        // 同一 freeId 重复定义或 freeId/paidId 跨角色链式冲突时无法明确授权付费目的地，必须拒绝。
        if pairs.contains_key(free)
            || paid_metadata_cache.contains_key(free)
            || pairs.contains_key(paid)
        {
            return Err(common::plugin_error(
                ErrorKind::upstream_unknown(),
                "ambiguous WorkBuddy model rate-limit lines",
            ));
        }
        let paid_metadata: &BTreeMap<String, Value> = match uncached_paid_row {
            Some(paid_row) => {
                let mut paid_model =
                    parse_models(std::slice::from_ref(paid_row), "account-config")?
                        .models
                        .remove(0);
                apply_transport_metadata(&mut paid_model.metadata, config);
                paid_metadata_cache
                    .entry(paid)
                    .or_insert(paid_model.metadata)
            }
            None => &paid_metadata_cache[paid],
        };
        pairs.insert(
            free.into(),
            json!({
                "freeId": free, "paidId": paid, "allowPaidSwitch": allow,
                "displayName": line.get("displayName").and_then(Value::as_str),
                "paidMetadata": paid_metadata,
            }),
        );
    }
    Ok(pairs)
}

pub(crate) fn paid_line(
    host: &GuestHost,
    provider: &ProviderSnapshot,
    region: Region,
    free_id: &str,
) -> Result<Option<Value>, PluginError> {
    let config = load_config(host, region, auth::headers(provider, region)?)?;
    Ok(paid_lines(&config)?.remove(free_id))
}

fn client_catalog(config: &Value) -> Result<DiscoverResponse, PluginError> {
    let rows = catalog_rows(config)?;
    let agents = config
        .get("agents")
        .and_then(Value::as_array)
        .ok_or_else(|| {
            common::plugin_error(
                ErrorKind::upstream_unknown(),
                "WorkBuddy configuration has no client model list",
            )
        })?;
    let nonempty = |agent: &&Value| {
        agent
            .get("models")
            .and_then(Value::as_array)
            .is_some_and(|models| !models.is_empty())
    };
    let agent = agents
        .iter()
        .find(|agent| {
            agent
                .get("tags")
                .and_then(Value::as_array)
                .is_some_and(|tags| tags.iter().any(|tag| tag.as_str() == Some("default")))
        })
        .or_else(|| {
            agents
                .iter()
                .find(|agent| agent.get("name").and_then(Value::as_str) == Some("cli"))
        })
        .or_else(|| agents.iter().find(nonempty))
        .ok_or_else(|| {
            common::plugin_error(
                ErrorKind::upstream_unknown(),
                "WorkBuddy configuration has no client model list",
            )
        })?;
    let pairs = paid_lines(config)?;
    let agent_models = agent
        .get("models")
        .and_then(Value::as_array)
        .filter(|models| !models.is_empty())
        .ok_or_else(|| {
            common::plugin_error(
                ErrorKind::upstream_unknown(),
                "WorkBuddy configuration has no client model list",
            )
        })?;
    let mut agent_rows = Vec::with_capacity(agent_models.len());
    let mut agent_ids = BTreeSet::new();
    for entry in agent_models {
        let name = entry.as_str().ok_or_else(|| {
            common::plugin_error(
                ErrorKind::upstream_unknown(),
                "invalid WorkBuddy client model list",
            )
        })?;
        if let Some(row) = rows
            .iter()
            .find(|row| row.get("id").and_then(Value::as_str) == Some(name))
            .or_else(|| {
                rows.iter()
                    .find(|row| row.get("name").and_then(Value::as_str) == Some(name))
            })
        {
            let id = row.get("id").and_then(Value::as_str).ok_or_else(|| {
                common::plugin_error(
                    ErrorKind::upstream_unknown(),
                    "model catalog entry has no ID",
                )
            })?;
            if agent_ids.insert(id) {
                agent_rows.push((id, row));
            }
        }
    }
    // 对齐官方客户端 filterVisiblePaidLineModels：仅当配对的 freeId 与 paidId
    // 同在当前账号默认 agent 名单中时隐藏 paidId，不从 paidId 反查猜测实验分桶。
    let hidden_paid_ids: BTreeSet<&str> = pairs
        .iter()
        .filter_map(|(free, line)| {
            let paid = line["paidId"].as_str()?;
            (agent_ids.contains(free.as_str()) && agent_ids.contains(paid)).then_some(paid)
        })
        .collect();
    let mut selected = Vec::with_capacity(agent_rows.len());
    for (id, row) in agent_rows {
        if !hidden_paid_ids.contains(id) {
            selected.push(row);
        }
    }
    // hidden_paid_ids ⊆ agent_ids，直接用 agent_ids 去重即可避免重复添加或泄露已隐藏的 paidId。
    for row in rows.iter().filter(|row| image_model(row)) {
        let id = row.get("id").and_then(Value::as_str).ok_or_else(|| {
            common::plugin_error(
                ErrorKind::upstream_unknown(),
                "image model catalog entry has no ID",
            )
        })?;
        if agent_ids.insert(id) {
            selected.push(row);
        }
    }
    if selected.is_empty() {
        return Err(common::plugin_error(
            ErrorKind::upstream_unknown(),
            "WorkBuddy client model list has no catalog matches",
        ));
    }
    let mut response = parse_models(selected, "account-config")?;
    for model in &mut response.models {
        apply_transport_metadata(&mut model.metadata, config);
        if let Some(line) = pairs.get(&model.id) {
            if let Some(name) = line
                .get("displayName")
                .and_then(Value::as_str)
                .filter(|name| !name.trim().is_empty())
            {
                name.clone_into(&mut model.display_name);
            }
            model
                .metadata
                .insert("workbuddy_paid_line".into(), line.clone());
        }
    }
    Ok(response)
}

/// 仅传播官方配置中存在且类型正确的传输属性，不写入私有状态。
fn apply_transport_metadata(metadata: &mut BTreeMap<String, Value>, config: &Value) {
    if let Some(deployment) = config.get("deploymentType").and_then(Value::as_str) {
        metadata.insert("workbuddy_deployment_type".into(), json!(deployment));
    }
    if let Some(disable_optimization) = config
        .pointer("/productFeatures/DisableYuanbaoChannel")
        .and_then(Value::as_bool)
    {
        metadata.insert(
            "workbuddy_disable_model_optimization".into(),
            json!(disable_optimization),
        );
    }
    if let Some(gzip) = config
        .pointer("/productFeatures/RequestBodyGzip")
        .and_then(Value::as_bool)
    {
        metadata.insert("workbuddy_request_body_gzip".into(), json!(gzip));
    }
}

/// 官方客户端的关思考判定：`onlyReasoning` 的模型恒推理；否则仅当
/// `reasoning.canDisableThinking` 未显式为 false 时可关。
fn can_disable_thinking(row: &Value) -> bool {
    row.get("onlyReasoning").and_then(Value::as_bool) != Some(true)
        && row
            .pointer("/reasoning/canDisableThinking")
            .and_then(Value::as_bool)
            != Some(false)
}

/// 目录的 supportedEfforts 不含关闭档。可关思考的模型补 "none"，宿主才会
/// 把 off 生成为 `reasoning_effort:"none"`（否则 off 档被隐藏）；
/// 不可关的模型保持原档位表，off 对其不可见。
fn effort_values(row: &Value, efforts: &[Value]) -> Result<Value, PluginError> {
    stravia_vendor_common::ensure_native_platform();
    let source =
        serde_json::Map::from_iter([("reasoning_efforts".into(), Value::Array(efforts.to_vec()))]);
    let mut normalized = stravia_vendor_sdk::platform::normalize_source_metadata(&source)?;
    let Some(Value::Array(mut values)) = normalized.remove("reasoning_efforts") else {
        return Err(common::plugin_error(
            ErrorKind::Invalid,
            "invalid normalized reasoning efforts",
        ));
    };
    if can_disable_thinking(row)
        && !values.iter().any(|value| {
            value
                .as_str()
                .is_some_and(|v| v.eq_ignore_ascii_case("none"))
        })
    {
        values.insert(0, json!("none"));
    }
    Ok(Value::Array(values))
}

fn parse_models<'a>(
    rows: impl IntoIterator<Item = &'a Value>,
    source: &str,
) -> Result<DiscoverResponse, PluginError> {
    let rows = rows.into_iter();
    let mut models = Vec::with_capacity(rows.size_hint().0);
    let mut seen = BTreeSet::new();
    for row in rows {
        let id = row
            .as_str()
            .or_else(|| row.get("id").and_then(Value::as_str))
            .ok_or_else(|| {
                common::plugin_error(
                    ErrorKind::upstream_unknown(),
                    "model catalog entry has no ID",
                )
            })?;
        if !valid_id(id) || !seen.insert(id) {
            return Err(common::plugin_error(
                ErrorKind::upstream_unknown(),
                "model catalog contains invalid or duplicate IDs",
            ));
        }
        let mut metadata = BTreeMap::from([("workbuddy_catalog_source".into(), json!(source))]);
        for (from, to) in [
            ("supportsToolCall", "tool_call"),
            ("supportsReasoning", "reasoning"),
        ] {
            if let Some(value) = row.get(from).and_then(Value::as_bool) {
                metadata.insert(to.into(), json!(value));
            }
        }
        let mut limit = serde_json::Map::new();
        for (from, to) in [
            ("maxAllowedSize", "context"),
            ("maxInputTokens", "input"),
            ("maxOutputTokens", "output"),
        ] {
            if let Some(value) = row.get(from).and_then(Value::as_u64) {
                limit.insert(to.into(), json!(value));
            }
        }
        if !limit.is_empty() {
            metadata.insert("limit".into(), Value::Object(limit));
        }
        let image = image_model(row);
        if image {
            let references = row
                .get("tags")
                .and_then(Value::as_array)
                .is_some_and(|tags| {
                    tags.iter()
                        .any(|tag| tag.as_str() == Some("image-to-image"))
                });
            metadata.insert(
                "modalities".into(),
                json!({
                    "input": if references { vec!["text", "image"] } else { vec!["text"] },
                    "output": ["image"]
                }),
            );
        } else if let Some(images) = row.get("supportsImages").and_then(Value::as_bool) {
            let input = if images {
                vec!["text", "image"]
            } else {
                vec!["text"]
            };
            metadata.insert(
                "modalities".into(),
                json!({"input": input, "output": ["text"]}),
            );
        }
        if let Some(efforts) = row
            .pointer("/reasoning/supportedEfforts")
            .and_then(Value::as_array)
        {
            metadata.insert("reasoning_efforts".into(), effort_values(row, efforts)?);
        }
        // 目录的 reasoning.effort 是固定档、defaultEffort 是默认档；
        // 推理缺省注入 effort 时优先取目录声明值。
        if let Some(effort) = row
            .pointer("/reasoning/defaultEffort")
            .or_else(|| row.pointer("/reasoning/effort"))
            .and_then(Value::as_str)
        {
            metadata.insert("reasoning_default_effort".into(), json!(effort));
        }
        models.push(DiscoveredModel {
            id: id.into(),
            display_name: row.get("name").and_then(Value::as_str).unwrap_or(id).into(),
            family: None,
            selector: image.then(|| id.into()),
            capabilities: vec![if image { "media_image" } else { "infer" }.into()],
            metadata,
        });
    }
    Ok(DiscoverResponse {
        models,
        next_cursor: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn image_models_are_discovered_outside_the_chat_agent_without_promoting_vision() {
        let config = json!({
            "agents": [{"name":"cli", "tags":["default"], "models":["vision"]}],
            "models": [
                {"id":"vision", "supportsImages":true},
                {"id":"hunyuan-image-v3.0-art", "tags":["text-to-image"]},
                {"id":"hidden-chat", "supportsImages":true}
            ]
        });
        let response = client_catalog(&config).unwrap();
        let vision = &response.models[0];
        assert_eq!(vision.id, "vision");
        assert_eq!(vision.capabilities, ["infer"]);
        assert_eq!(
            vision.metadata["modalities"],
            json!({"input":["text","image"], "output":["text"]})
        );
        let image = &response.models[1];
        assert_eq!(image.id, "hunyuan-image-v3.0-art");
        assert_eq!(image.capabilities, ["media_image"]);
        assert_eq!(
            image.metadata["modalities"],
            json!({"input":["text"], "output":["image"]})
        );
        assert!(
            !response
                .models
                .iter()
                .any(|model| model.id == "hidden-chat")
        );
    }

    #[test]
    fn rejects_ambiguous_model_configuration() {
        for text in ["glm-5.3\nglm-5.3", "glm 5.3", "model\u{0000}"] {
            let options = BTreeMap::from([("model_ids".into(), json!(text))]);
            assert_eq!(validate(&options).issues[0].code, "invalid_model_ids");
        }
        let options = BTreeMap::from([("model_ids".into(), json!("glm-5.3\n\nkimi-k3-1"))]);
        assert_eq!(
            configured_ids(&options).unwrap(),
            vec!["glm-5.3", "kimi-k3-1"]
        );
    }

    #[test]
    fn off_level_is_advertised_only_for_models_that_can_disable_thinking() {
        let rows: Vec<Value> = serde_json::from_str(
            r#"[
            {"id":"deepseek-v4-pro","onlyReasoning":false,"supportsReasoning":true,
             "reasoning":{"canDisableThinking":true,"supportedEfforts":[null," ","default","NULL"," high ","xhigh"]}},
            {"id":"glm-5.3","onlyReasoning":true,"supportsReasoning":true,
             "reasoning":{"canDisableThinking":true,"supportedEfforts":["low","high","max"]}},
            {"id":"hy3","onlyReasoning":true,"supportsReasoning":true,
             "reasoning":{"canDisableThinking":false,"supportedEfforts":["low","high"]}},
            {"id":"x-nodisable","onlyReasoning":false,"supportsReasoning":true,
             "reasoning":{"canDisableThinking":false,"supportedEfforts":["high"]}}
        ]"#,
        )
        .unwrap();
        let models = parse_models(&rows, "test").unwrap().models;
        let values = |id: &str| {
            let model = models.iter().find(|model| model.id == id).unwrap();
            model.metadata["reasoning_efforts"].clone()
        };
        assert_eq!(values("deepseek-v4-pro"), json!(["none", "high", "xhigh"]));
        assert_eq!(values("glm-5.3"), json!(["low", "high", "max"]));
        assert_eq!(values("hy3"), json!(["low", "high"]));
        assert_eq!(values("x-nodisable"), json!(["high"]));
    }

    #[test]
    fn shared_paid_line_keeps_assigned_free_bucket_without_leaking_siblings() {
        let make_config = |agent_models: Value| {
            json!({
                "deploymentType": "SaaS-paid",
                "productFeatures": {"DisableYuanbaoChannel": true, "RequestBodyGzip": false},
                "agents": [{"name": "cli", "tags": ["default"], "models": agent_models}],
                "models": [
                    {"id": "hy4flash-free", "name": "Hy4 flash", "supportsToolCall": true, "maxOutputTokens": 32000},
                    {"id": "hy4flashctrl", "name": "Hy4 flash", "supportsToolCall": true, "maxOutputTokens": 32000},
                    {"id": "hy4flashdev-exp1", "name": "Hy4 flash", "supportsToolCall": true, "maxOutputTokens": 32000},
                    {"id": "hy4flashdev-exp2", "name": "Hy4 flash", "supportsToolCall": true, "maxOutputTokens": 32000},
                    {"id": "hy4flash", "name": "Hy4 flash", "supportsToolCall": true, "maxOutputTokens": 64000},
                    {"id": "glm-5.3", "name": "GLM-5.3", "supportsToolCall": true}
                ],
                "productFeaturesConfig": {"ModelRateLimitCap": {"lines": [
                    {"freeId": "hy4flash-free", "paidId": "hy4flash", "displayName": "Hy4 flash", "allowPaidSwitch": true},
                    {"freeId": "hy4flashctrl", "paidId": "hy4flash", "displayName": "Hy4 flash", "allowPaidSwitch": true},
                    {"freeId": "hy4flashdev-exp1", "paidId": "hy4flash", "displayName": "Hy4 flash", "allowPaidSwitch": true},
                    {"freeId": "hy4flashdev-exp2", "paidId": "hy4flash", "displayName": "Hy4 flash", "allowPaidSwitch": true}
                ]}}
            })
        };

        // 默认分桶与实验分桶都只隐藏共享 paidId 并保留各自 freeId 的原始相对顺序；
        // 复用缓存的 paidMetadata 须保留付费模型专属字段与传输开关。
        for (roster, expected_ids, expected_free) in [
            (
                json!(["hy4flash-free", "hy4flash", "glm-5.3"]),
                ["hy4flash-free", "glm-5.3"],
                "hy4flash-free",
            ),
            (
                json!(["hy4flashctrl", "hy4flash", "glm-5.3"]),
                ["hy4flashctrl", "glm-5.3"],
                "hy4flashctrl",
            ),
            (
                json!(["hy4flash", "glm-5.3", "hy4flashctrl"]),
                ["glm-5.3", "hy4flashctrl"],
                "hy4flashctrl",
            ),
            (
                json!(["hy4flashdev-exp2", "hy4flash", "glm-5.3"]),
                ["hy4flashdev-exp2", "glm-5.3"],
                "hy4flashdev-exp2",
            ),
        ] {
            let discovered = client_catalog(&make_config(roster)).unwrap();
            let ids: Vec<&str> = discovered.models.iter().map(|m| m.id.as_str()).collect();
            assert_eq!(ids, expected_ids);
            let free_model = discovered
                .models
                .iter()
                .find(|m| m.id == expected_free)
                .unwrap();
            let pair = &free_model.metadata["workbuddy_paid_line"];
            assert_eq!(pair["freeId"], expected_free);
            assert_eq!(pair["paidId"], "hy4flash");
            assert_eq!(pair["allowPaidSwitch"], true);
            assert_eq!(pair["paidMetadata"]["limit"]["output"], 64000);
            assert_eq!(pair["paidMetadata"]["workbuddy_deployment_type"], "SaaS-paid");
            assert_eq!(
                pair["paidMetadata"]["workbuddy_disable_model_optimization"],
                true
            );
            assert_eq!(pair["paidMetadata"]["workbuddy_request_body_gzip"], false);
        }

        // 名单仅含 paidId、不含任何配对 freeId 时原样保留 paidId，不猜测实验分桶。
        let paid_only = client_catalog(&make_config(json!(["hy4flash", "glm-5.3"]))).unwrap();
        let ids: Vec<&str> = paid_only.models.iter().map(|m| m.id.as_str()).collect();
        assert_eq!(ids, ["hy4flash", "glm-5.3"]);
        assert!(
            !paid_only.models[0]
                .metadata
                .contains_key("workbuddy_paid_line")
        );
    }

    #[test]
    fn rejects_duplicate_free_id_and_chained_rate_limit_lines() {
        let models = json!([
            {"id": "a", "name": "A"},
            {"id": "b", "name": "B"},
            {"id": "c", "name": "C"}
        ]);
        for lines in [
            // 同一 freeId 映射到多个付费线路
            json!([
                {"freeId": "a", "paidId": "b", "allowPaidSwitch": true},
                {"freeId": "a", "paidId": "c", "allowPaidSwitch": true}
            ]),
            // 同一 freeId 重复声明
            json!([
                {"freeId": "a", "paidId": "b", "allowPaidSwitch": true},
                {"freeId": "a", "paidId": "b", "allowPaidSwitch": true}
            ]),
            // 正序链式冲突：b 同时作为 paidId 与 freeId
            json!([
                {"freeId": "a", "paidId": "b", "allowPaidSwitch": true},
                {"freeId": "b", "paidId": "c", "allowPaidSwitch": true}
            ]),
            // 逆序链式冲突：b 同时作为 freeId 与 paidId
            json!([
                {"freeId": "b", "paidId": "c", "allowPaidSwitch": true},
                {"freeId": "a", "paidId": "b", "allowPaidSwitch": true}
            ]),
            // 互指循环
            json!([
                {"freeId": "a", "paidId": "b", "allowPaidSwitch": true},
                {"freeId": "b", "paidId": "a", "allowPaidSwitch": true}
            ]),
        ] {
            let config = json!({
                "agents": [{"name": "cli", "tags": ["default"], "models": ["a", "b", "c"]}],
                "models": models,
                "productFeaturesConfig": {"ModelRateLimitCap": {"lines": lines}}
            });
            let err = client_catalog(&config).unwrap_err();
            assert_eq!(err.message, "ambiguous WorkBuddy model rate-limit lines");
        }
    }
}
