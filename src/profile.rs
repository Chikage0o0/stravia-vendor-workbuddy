use std::collections::BTreeSet;

use semver::Version;
use stravia_vendor_sdk::{
    AuthDescriptor, AuthFlow, CANONICAL_FORMAT_VERSION, Capability, ChannelDescriptor, ConfigField,
    ConfigFieldKind, DataCompatibility, NetworkDeclaration, OriginDeclaration, OriginHost,
    ProviderDescriptor, StaticProtocol, VendorDescriptor, VendorKind,
};

use crate::{Region, VENDOR_ID, messages};

pub(crate) fn descriptor() -> VendorDescriptor {
    let capabilities = BTreeSet::from([
        Capability::Infer,
        Capability::MediaImage,
        Capability::AuthOauth,
        Capability::ModelDiscovery,
        Capability::Allowance,
        Capability::ConfigValidation,
    ]);
    let channels = [Region::Cn, Region::Intl]
        .into_iter()
        .map(|region| ChannelDescriptor {
            id: region.id().into(),
            catalog_id: None,
            name: match region {
                Region::Cn => messages::channel_cn(),
                Region::Intl => messages::channel_intl(),
            },
            description: Some(match region {
                Region::Cn => messages::channel_cn_description(),
                Region::Intl => messages::channel_intl_description(),
            }),
            auth: Some(AuthDescriptor {
                flow: AuthFlow::DeviceCode,
                callback: None,
                manual_input: None,
                supports_refresh_token: false,
            }),
            protocol: Some("openai-compatible".into()),
            protocols: Vec::new(),
            static_protocol: Some(StaticProtocol::Fixed(crate::PROTOCOL.into())),
            default_base_url: Some(region.origin().into()),
            default_models_source: None,
            consumes_catalog_models: false,
            capabilities: capabilities.clone(),
            client_header_names: BTreeSet::new(),
            model_capabilities: BTreeSet::new(),
        })
        .collect();
    VendorDescriptor {
        vendor_id: VENDOR_ID.into(),
        version: Version::parse(env!("CARGO_PKG_VERSION")).expect("valid Cargo version"),
        display_name: "WorkBuddy".into(),
        description: Some("WorkBuddy China and international browser-login provider".into()),
        authors: vec!["Chikage0o0 <chikage@939.me>".into()],
        canonical_format_version: CANONICAL_FORMAT_VERSION,
        kind: VendorKind::Dedicated,
        icon_svg: None,
        supports_tool_feedback: false,
        forwards_responses_image_generation: Some(false),
        egress_shapes: vec![serde_json::from_str(include_str!("../assets/workbuddy.json"))
            .expect("valid embedded WorkBuddy egress shape")],
        providers: vec![ProviderDescriptor {
            provider_id: VENDOR_ID.into(),
            catalog_id: None,
            icon_svg: Some(include_str!("../assets/workbuddy.svg").into()),
            display_name: "WorkBuddy".into(),
            description: Some("Unofficial WorkBuddy integration; account and model availability are controlled by the upstream service.".into()),
            channels,
            capabilities,
            image_reference_limits: Default::default(),
            default_image_reference_limit: Some(crate::media_generation::MAX_REFERENCES),
            supports_transparent_image_background: false,
            website: Some("https://www.workbuddy.ai".into()),
            implementation: None,
            config_groups: Vec::new(),
            config_fields: vec![ConfigField {
                key: "auto_paid_on_rate_limit".into(),
                label: messages::auto_paid_on_rate_limit(),
                description: Some(messages::auto_paid_on_rate_limit_description()),
                kind: ConfigFieldKind::Bool,
                required: false,
                default_json: Some(false.into()),
                group: None,
                secret: false,
                min: None,
                max: None,
                max_length: None,
                pattern: None,
                visible_when: None,
            }],
            network: NetworkDeclaration {
                extra_origins: vec![OriginDeclaration {
                    scheme: "https".into(),
                    host: OriginHost::Regex {
                        regex: crate::media_generation::IMAGE_CDN_HOST_REGEX.into(),
                    },
                    port: None,
                }],
                ..Default::default()
            },
            data_compat: DataCompatibility::default(),
        }],
    }
}
