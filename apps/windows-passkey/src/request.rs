use crate::{
    MAX_CLIENT_DATA, MAX_TIMEOUT_MS, Reject, Result,
    cbor::{self, Value},
};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use sha2::{Digest, Sha256};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OperationKind {
    Create,
    Get,
}

#[derive(Debug, PartialEq, Eq)]
pub struct Summary {
    pub kind: OperationKind,
    pub origin: String,
    pub rp_id: String,
    pub request_sha256: [u8; 32],
    pub client_data_sha256: [u8; 32],
    pub timeout_ms: u32,
}

pub enum Request {
    ApiVersion,
    PlatformAvailable,
    /// Match this UUID against an inflight operation in the *same authenticated
    /// session grant*. Windows may use a separate WTS channel for cancellation.
    Cancel {
        cancellation: [u8; 16],
    },
    Authenticate(Box<Prepared>),
}
pub struct Prepared {
    summary: Summary,
    cancellation: Option<[u8; 16]>,
    transaction: Option<[u8; 16]>,
    caller_window: Option<u64>,
    client_data: Vec<u8>,
    options: Options,
    operation: Operation,
}
struct Options {
    attachment: u32,
    verification: u32,
    attestation: u32,
    resident: u32,
}
#[derive(Clone, Debug, PartialEq, Eq)]
struct CredDescriptor {
    id: Vec<u8>,
    transports: u32,
}
enum Operation {
    Create {
        rp_name: String,
        user_id: Vec<u8>,
        user_name: String,
        display_name: String,
        algorithms: Vec<i32>,
        exclude: Vec<CredDescriptor>,
        cred_protect: Option<u32>,
        hmac_secret: bool,
        min_pin_length: bool,
        cred_blob: Option<Vec<u8>>,
    },
    Get {
        allow: Vec<CredDescriptor>,
    },
}
impl Prepared {
    pub fn summary(&self) -> &Summary {
        &self.summary
    }
    pub fn cancellation_id(&self) -> Option<[u8; 16]> {
        self.cancellation
    }
    pub fn transaction_id(&self) -> Option<[u8; 16]> {
        self.transaction
    }
    /// An untrusted remote source identity hint, never a local UI owner HWND.
    pub fn caller_window(&self) -> Option<u64> {
        self.caller_window
    }
    pub fn client_data_json(&self) -> &[u8] {
        &self.client_data
    }
}

type DetailedResult<T> = std::result::Result<T, (Reject, &'static str)>;

fn with_reason<T>(res: Result<T>, reason: &'static str) -> DetailedResult<T> {
    res.map_err(|reject| (reject, reason))
}

fn guid(value: Option<&Value>) -> Result<Option<[u8; 16]>> {
    match value {
        None | Some(Value::Null) => Ok(None),
        Some(v) => v.bytes()?.try_into().map(Some).map_err(|_| Reject::Invalid),
    }
}
fn uint(v: Option<&Value>, default: u32) -> Result<u32> {
    match v {
        None | Some(Value::Null) => Ok(default),
        Some(v) => v.uint(),
    }
}
fn flag(v: Option<&Value>) -> Result<bool> {
    match v {
        None | Some(Value::Null) => Ok(false),
        Some(v) => v.boolean(),
    }
}
fn validate_common_outer(outer: &Value) -> DetailedResult<Option<[u8; 16]>> {
    if with_reason(
        flag(outer.field("thirdPartyPayment")),
        "outer_third_party_payment",
    )? || with_reason(flag(outer.field("remoteWebAuthn")), "outer_remote_webauthn")?
        || with_reason(flag(outer.field("autoFill")), "outer_autofill")?
    {
        return Err((Reject::Unsupported, "outer_unsupported_mode"));
    }
    let _ = with_reason(
        flag(outer.field("filterHybridTransport")),
        "outer_filter_hybrid",
    )?;
    let _ = with_reason(
        flag(outer.field("pluginAutofillScenarioSupported")),
        "outer_plugin_autofill_flag",
    )?;
    let _ = with_reason(
        flag(outer.field("browserInPrivateMode")),
        "outer_in_private",
    )?;
    if with_reason(
        uint(outer.field("authenticatorInfoLogoRequestType"), 0),
        "outer_logo_request",
    )? != 0
    {
        return Err((Reject::Unsupported, "outer_logo_request_nonzero"));
    }
    if let Some(uv_tx) = with_reason(guid(outer.field("uvTransactionId")), "outer_uv_tx_id")?
        && uv_tx != [0; 16]
    {
        return Err((Reject::Unsupported, "outer_uv_tx_id_nonzero"));
    }
    // The specification prose uses transactionid while its wire example uses
    // transactionId. Accept either documented spelling, never two identities.
    if outer.field("transactionId").is_some() && outer.field("transactionid").is_some() {
        return Err((Reject::Invalid, "outer_duplicate_transaction_id"));
    }
    with_reason(
        guid(
            outer
                .field("transactionId")
                .or_else(|| outer.field("transactionid")),
        ),
        "outer_transaction_id",
    )
}
fn string(v: &Value) -> Result<String> {
    let s = v.text()?;
    if s.is_empty() || s.len() > 4096 || s.contains('\0') {
        return Err(Reject::Invalid);
    }
    Ok(s.into())
}
fn optional_string(v: Option<&Value>) -> Result<Option<String>> {
    let Some(v) = v else {
        return Ok(None);
    };
    if matches!(v, Value::Null) {
        return Ok(None);
    }
    let s = v.text()?;
    if s.len() > 4096 || s.contains('\0') {
        return Err(Reject::Invalid);
    }
    Ok(Some(s.into()))
}
fn validate_optional_json_ext(v: Option<&Value>) -> Result<()> {
    let Some(v) = v else {
        return Ok(());
    };
    if v.is_inactive_default() {
        return Ok(());
    }
    let text = match v {
        Value::Text(s) => s.as_str(),
        Value::Bytes(b) => std::str::from_utf8(b).map_err(|_| Reject::Invalid)?,
        _ => return Err(Reject::Invalid),
    };
    if text.trim().is_empty() || text.trim() == "{}" {
        return Ok(());
    }
    Err(Reject::Unsupported)
}
fn credentials(v: Option<&Value>) -> DetailedResult<Vec<CredDescriptor>> {
    let Some(v) = v else {
        return Ok(Vec::new());
    };
    let list = with_reason(v.array(), "cred_list_type")?;
    if list.len() > 128 {
        return Err((Reject::Invalid, "cred_list_too_large"));
    }
    list.iter()
        .map(|entry| {
            with_reason(
                entry.fields_or_inactive(&["id", "type", "transports"]),
                "cred_unknown_field",
            )?;
            let kind = with_reason(
                entry.required("type").and_then(Value::text),
                "cred_type_field",
            )?;
            if kind != "public-key" {
                return Err((Reject::Unsupported, "cred_non_public_key"));
            }
            let transports = with_reason(uint(entry.field("transports"), 0), "cred_transports")?;
            let id = with_reason(entry.required("id").and_then(Value::bytes), "cred_id_field")?;
            if id.is_empty() || id.len() > 4096 {
                return Err((Reject::Invalid, "cred_id_length"));
            }
            Ok(CredDescriptor {
                id: id.to_vec(),
                transports,
            })
        })
        .collect()
}

/// Extract the outer CBOR `"command"` integer for metadata-only diagnostics
/// without exposing any relying party, origin, username, or credential bytes.
pub fn diagnostic_command(bytes: &[u8]) -> Option<u32> {
    let outer = cbor::decode(bytes).ok()?;
    outer.field("command")?.uint().ok()
}

impl Request {
    pub fn parse(bytes: &[u8]) -> Result<Self> {
        Self::parse_detailed(bytes).map_err(|(reject, _)| reject)
    }

    /// Parses one MS-RDPEWA CBOR request and returns a static, metadata-only
    /// diagnostic tag on rejection.
    pub fn parse_detailed(bytes: &[u8]) -> DetailedResult<Self> {
        let outer = with_reason(cbor::decode(bytes), "cbor_decode_outer")?;
        let command = with_reason(
            outer.required("command").and_then(Value::uint),
            "outer_command",
        )?;
        if command == 6 || command == 8 {
            with_reason(
                outer.fields(&[
                    "command",
                    "flags",
                    "timeout",
                    "transactionId",
                    "transactionid",
                    "thirdPartyPayment",
                    "remoteWebAuthn",
                    "filterHybridTransport",
                    "authenticatorInfoLogoRequestType",
                    "pluginAutofillScenarioSupported",
                    "uvTransactionId",
                    "browserInPrivateMode",
                    "autoFill",
                ]),
                "capability_outer_field",
            )?;
            let _ = validate_common_outer(&outer)?;
            if with_reason(uint(outer.field("flags"), 0), "capability_flags")? != 0
                || with_reason(uint(outer.field("timeout"), 0), "capability_timeout")? != 0
            {
                return Err((Reject::Unsupported, "capability_nonzero_flags_or_timeout"));
            }
            return Ok(if command == 6 {
                Self::PlatformAvailable
            } else {
                Self::ApiVersion
            });
        }
        if command == 7 {
            with_reason(
                outer.fields(&[
                    "command",
                    "request",
                    "flags",
                    "timeout",
                    "transactionId",
                    "transactionid",
                    "thirdPartyPayment",
                    "remoteWebAuthn",
                    "filterHybridTransport",
                    "authenticatorInfoLogoRequestType",
                    "pluginAutofillScenarioSupported",
                    "uvTransactionId",
                    "browserInPrivateMode",
                    "autoFill",
                ]),
                "cancel_outer_field",
            )?;
            let _ = validate_common_outer(&outer)?;
            if with_reason(uint(outer.field("flags"), 0), "cancel_flags")? != 0
                || with_reason(uint(outer.field("timeout"), 0), "cancel_timeout")? != 0
            {
                return Err((Reject::Unsupported, "cancel_nonzero_flags_or_timeout"));
            }
            return Ok(Self::Cancel {
                cancellation: with_reason(guid(outer.field("request")), "cancel_guid")?
                    .ok_or((Reject::Invalid, "cancel_missing_guid"))?,
            });
        }
        if command != 5 {
            return Err((Reject::Unsupported, "unsupported_command"));
        }
        with_reason(
            outer.fields_or_inactive(&[
                "command",
                "request",
                "flags",
                "timeout",
                "transactionId",
                "transactionid",
                "webAuthNPara",
                "clientDataJSON",
                "thirdPartyPayment",
                "remoteWebAuthn",
                "filterHybridTransport",
                "authenticatorInfoLogoRequestType",
                "pluginAutofillScenarioSupported",
                "uvTransactionId",
                "browserInPrivateMode",
                "autoFill",
                // Advisory Windows 11 webauthn.dll metadata/hints:
                "linkedData",
                "hybridQrCodeState",
                "webauthnTransactionTipTestId",
                "excludeThirdPartyCredentials",
                "json",
            ]),
            "outer_active_unknown_field",
        )?;
        let transaction = validate_common_outer(&outer)?;
        with_reason(
            validate_optional_json_ext(outer.field("json")),
            "outer_json_ext",
        )?;
        let raw_timeout = with_reason(uint(outer.field("timeout"), 60_000), "outer_timeout")?;
        let timeout_ms = if raw_timeout == 0 {
            60_000
        } else {
            raw_timeout
        };
        if timeout_ms > MAX_TIMEOUT_MS {
            return Err((Reject::Unsupported, "timeout_exceeds_max"));
        }
        let parameters = with_reason(outer.required("webAuthNPara"), "missing_webauthn_para")?;
        with_reason(
            parameters.fields_or_inactive(&[
                "wnd",
                "attachment",
                "requireResident",
                "preferResident",
                "userVerification",
                "attestationPreference",
                "enterpriseAttestation",
                "cancellationId",
                "largeBlobSupport",
                "credLargeBlobOperation",
                "browserInPrivateMode",
                "autoFill",
                // Advisory Windows 11 webauthn.dll metadata/hints:
                "linkedData",
                "hybridQrCodeState",
                "webauthnTransactionTipTestId",
                "excludeThirdPartyCredentials",
                "json",
            ]),
            "param_active_unknown_field",
        )?;
        if with_reason(flag(parameters.field("autoFill")), "param_autofill")? {
            return Err((Reject::Unsupported, "param_autofill_enabled"));
        }
        let _ = with_reason(
            flag(parameters.field("browserInPrivateMode")),
            "param_in_private",
        )?;
        with_reason(
            validate_optional_json_ext(parameters.field("json")),
            "param_json_ext",
        )?;
        for (key, reason) in [
            ("enterpriseAttestation", "param_enterprise_attestation"),
            ("largeBlobSupport", "param_large_blob_support"),
            ("credLargeBlobOperation", "param_large_blob_op"),
        ] {
            if with_reason(uint(parameters.field(key), 0), reason)? != 0 {
                return Err((Reject::Unsupported, reason));
            }
        }
        let attachment = with_reason(uint(parameters.field("attachment"), 0), "param_attachment")?;
        let verification = with_reason(
            parameters
                .required("userVerification")
                .and_then(Value::uint),
            "param_user_verification",
        )?;
        let raw_attestation = with_reason(
            uint(parameters.field("attestationPreference"), 0),
            "param_attestation",
        )?;
        if attachment > 2 || !(1..=3).contains(&verification) || raw_attestation > 3 {
            return Err((Reject::Unsupported, "param_enum_out_of_range"));
        }
        let attestation = if raw_attestation == 0 {
            1
        } else {
            raw_attestation
        };
        let client_data = with_reason(
            outer.required("clientDataJSON").and_then(Value::bytes),
            "outer_client_data",
        )?;
        if client_data.is_empty() || client_data.len() > MAX_CLIENT_DATA {
            return Err((Reject::Invalid, "client_data_size"));
        }
        let raw = with_reason(
            outer.required("request").and_then(Value::bytes),
            "outer_request_bytes",
        )?;
        let Some((&kind, payload)) = raw.split_first() else {
            return Err((Reject::Invalid, "empty_ctap_request"));
        };
        let kind = match kind {
            1 => OperationKind::Create,
            2 => OperationKind::Get,
            _ => return Err((Reject::Unsupported, "unsupported_ctap_command")),
        };
        let create = kind == OperationKind::Create;

        const UV_MASK: u32 = 0x0040_0000 | 0x0080_0000 | 0x0100_0000;
        const CTAPCLT_SELECT_CREDENTIAL_ALLOW_UV: u32 = 0x0000_8000;
        const CTAPCLT_DUAL: u32 = 0x0004_0000;
        const CTAPCLT_CLIENT_PIN_REQUIRED: u32 = 0x0010_0000;
        const CTAPCLT_HMAC_SECRET_EXTENSION: u32 = 0x0400_0000;

        let flags = with_reason(uint(outer.field("flags"), 0), "outer_flags")?;
        let expected_uv = match verification {
            1 => 0x0040_0000,
            2 => 0x0080_0000,
            3 => 0x0100_0000,
            _ => unreachable!(),
        };
        let allowed_modifiers = if create {
            CTAPCLT_SELECT_CREDENTIAL_ALLOW_UV
                | CTAPCLT_DUAL
                | CTAPCLT_CLIENT_PIN_REQUIRED
                | CTAPCLT_HMAC_SECRET_EXTENSION
        } else {
            CTAPCLT_SELECT_CREDENTIAL_ALLOW_UV | CTAPCLT_DUAL
        };
        if flags != 0
            && ((flags & UV_MASK) != expected_uv || (flags & !(UV_MASK | allowed_modifiers)) != 0)
        {
            return Err((Reject::Unsupported, "unsupported_flags"));
        }

        let ctap = with_reason(cbor::decode(payload), "cbor_decode_ctap")?;
        with_reason(
            ctap.numbers(if create {
                &[1, 2, 3, 4, 5, 6, 7]
            } else {
                &[1, 2, 3, 4, 5]
            }),
            "ctap_unknown_key",
        )?;
        let hash: [u8; 32] = Sha256::digest(client_data).into();
        let ctap_hash = with_reason(
            ctap.required_number(if create { 1 } else { 2 })
                .and_then(Value::bytes),
            "ctap_client_data_hash",
        )?;
        if ctap_hash != hash {
            return Err((Reject::Invalid, "ctap_client_data_hash_mismatch"));
        }

        let mut cred_protect = None;
        let mut hmac_secret = create && (flags & CTAPCLT_HMAC_SECRET_EXTENSION) != 0;
        let mut min_pin_length = false;
        let mut cred_blob = None;
        if let Some(extensions) = ctap.number(if create { 6 } else { 4 }) {
            let ext_map = with_reason(extensions.map(), "ctap_extensions_type")?;
            if !create {
                if !ext_map.is_empty() {
                    return Err((Reject::Unsupported, "get_extension"));
                }
            } else {
                for (key, value) in ext_map {
                    let key_str = with_reason(key.text(), "create_extension_key")?;
                    match key_str {
                        "credProtect" => {
                            if !matches!(value, Value::Null) {
                                let level = with_reason(value.uint(), "create_ext_cred_protect")?;
                                if !(1..=3).contains(&level) {
                                    return Err((
                                        Reject::Unsupported,
                                        "create_ext_cred_protect_range",
                                    ));
                                }
                                cred_protect = Some(level);
                            }
                        }
                        "hmac-secret" | "hmacCreateSecret" => {
                            if !matches!(value, Value::Null) {
                                hmac_secret |=
                                    with_reason(value.boolean(), "create_ext_hmac_secret")?;
                            }
                        }
                        "minPinLength" => {
                            if !matches!(value, Value::Null) {
                                min_pin_length |=
                                    with_reason(value.boolean(), "create_ext_min_pin_length")?;
                            }
                        }
                        "credBlob" => {
                            if !matches!(value, Value::Null) {
                                let blob = with_reason(value.bytes(), "create_ext_cred_blob")?;
                                if blob.is_empty() || blob.len() > 256 {
                                    return Err((Reject::Invalid, "create_ext_cred_blob_size"));
                                }
                                cred_blob = Some(blob.to_vec());
                            }
                        }
                        "credProps" => {
                            // Browser-level credential properties extension (reported
                            // back via `deviceInfo.residentKey` in `response.rs`).
                            if !matches!(value, Value::Null) {
                                let _ = with_reason(value.boolean(), "create_ext_cred_props")?;
                            }
                        }
                        _ if value.is_inactive_default() => {}
                        _ => return Err((Reject::Unsupported, "create_extension_unknown")),
                    }
                }
            }
        }

        let (rp, rp_name_opt) = if create {
            let rp_obj = with_reason(ctap.required_number(2), "ctap_rp_missing")?;
            with_reason(
                rp_obj.fields_or_inactive(&["id", "name", "icon"]),
                "ctap_rp_field",
            )?;
            let _ = with_reason(optional_string(rp_obj.field("icon")), "ctap_rp_icon")?;
            let id = with_reason(rp_obj.required("id").and_then(string), "ctap_rp_id")?;
            let name = with_reason(optional_string(rp_obj.field("name")), "ctap_rp_name")?;
            (id, name)
        } else {
            let id = with_reason(ctap.required_number(1).and_then(string), "ctap_get_rp_id")?;
            (id, None)
        };
        let origin = with_reason(
            client_data_origin(client_data, &rp, create),
            "client_data_origin",
        )?;
        let mut resident =
            if with_reason(flag(parameters.field("preferResident")), "param_prefer_rk")? {
                2
            } else if with_reason(
                flag(parameters.field("requireResident")),
                "param_require_rk",
            )? {
                1
            } else {
                0
            };
        if let Some(options) = ctap.number(if create { 7 } else { 5 }) {
            with_reason(
                options.fields(if create { &["rk", "uv"] } else { &["up", "uv"] }),
                "ctap_options_field",
            )?;
            if let Some(uv) = options.field("uv") {
                let _ = with_reason(uv.boolean(), "ctap_options_uv")?;
            }
            if create {
                let rk = with_reason(flag(options.field("rk")), "ctap_options_rk")?;
                if rk && resident == 0 {
                    resident = 1;
                }
            } else if options
                .field("up")
                .is_some_and(|v| v == &Value::Bool(false))
            {
                return Err((Reject::Unsupported, "ctap_options_up_false"));
            } else if let Some(up) = options.field("up") {
                let _ = with_reason(up.boolean(), "ctap_options_up")?;
            }
        }
        let operation = if create {
            let user = with_reason(ctap.required_number(3), "ctap_user_missing")?;
            with_reason(
                user.fields_or_inactive(&["id", "name", "displayName", "icon"]),
                "ctap_user_field",
            )?;
            let _ = with_reason(optional_string(user.field("icon")), "ctap_user_icon")?;
            let user_id =
                with_reason(user.required("id").and_then(Value::bytes), "ctap_user_id")?.to_vec();
            if user_id.is_empty() || user_id.len() > 64 {
                return Err((Reject::Invalid, "ctap_user_id_size"));
            }
            let user_name = with_reason(optional_string(user.field("name")), "ctap_user_name")?
                .unwrap_or_default();
            let display_name = with_reason(
                optional_string(user.field("displayName")),
                "ctap_user_display_name",
            )?
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| user_name.clone());
            let rp_name = rp_name_opt
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| rp.clone());
            let algorithms = with_reason(
                ctap.required_number(4).and_then(Value::array),
                "ctap_algorithms_missing",
            )?;
            if algorithms.is_empty() || algorithms.len() > 64 {
                return Err((Reject::Invalid, "ctap_algorithms_size"));
            }
            let algorithms = algorithms
                .iter()
                .map(|p| {
                    with_reason(p.fields(&["type", "alg"]), "ctap_alg_field")?;
                    if with_reason(p.required("type").and_then(Value::text), "ctap_alg_type")?
                        != "public-key"
                    {
                        return Err((Reject::Unsupported, "ctap_alg_non_public_key"));
                    }
                    let Value::Integer(alg) = with_reason(p.required("alg"), "ctap_alg_missing")?
                    else {
                        return Err((Reject::Invalid, "ctap_alg_not_int"));
                    };
                    i32::try_from(*alg).map_err(|_| (Reject::Invalid, "ctap_alg_range"))
                })
                .collect::<DetailedResult<Vec<_>>>()?;
            Operation::Create {
                rp_name,
                user_id,
                user_name,
                display_name,
                algorithms,
                exclude: credentials(ctap.number(5))?,
                cred_protect,
                hmac_secret,
                min_pin_length,
                cred_blob,
            }
        } else {
            if resident != 0 || raw_attestation > 1 {
                return Err((Reject::Unsupported, "get_unexpected_create_options"));
            }
            Operation::Get {
                allow: credentials(ctap.number(3))?,
            }
        };
        let caller_window = match parameters.field("wnd") {
            None | Some(Value::Null) => None,
            Some(wnd) => Some(with_reason(wnd.u64(), "param_wnd")?),
        };
        Ok(Self::Authenticate(Box::new(Prepared {
            summary: Summary {
                kind,
                origin,
                rp_id: rp,
                request_sha256: Sha256::digest(bytes).into(),
                client_data_sha256: hash,
                timeout_ms,
            },
            cancellation: with_reason(guid(parameters.field("cancellationId")), "param_cancel_id")?,
            transaction,
            caller_window,
            client_data: client_data.to_vec(),
            options: Options {
                attachment,
                verification,
                attestation,
                resident,
            },
            operation,
        })))
    }
}

fn client_data_origin(bytes: &[u8], rp: &str, create: bool) -> Result<String> {
    // Known duplicate security fields are rejected by serde. Unknown client data
    // fields remain opaque signed bytes, as required by WebAuthn; not templates.
    #[derive(serde::Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct ClientData {
        r#type: String,
        challenge: String,
        origin: String,
        #[serde(default)]
        cross_origin: bool,
        top_origin: Option<String>,
    }
    let data: ClientData = serde_json::from_slice(bytes).map_err(|_| Reject::Invalid)?;
    if data.r#type
        != if create {
            "webauthn.create"
        } else {
            "webauthn.get"
        }
    {
        return Err(Reject::Invalid);
    }
    let challenge = URL_SAFE_NO_PAD
        .decode(&data.challenge)
        .map_err(|_| Reject::Invalid)?;
    if challenge.is_empty()
        || challenge.len() > 1024
        || URL_SAFE_NO_PAD.encode(&challenge) != data.challenge
    {
        return Err(Reject::Invalid);
    }
    if data.cross_origin || data.top_origin.is_some() {
        return Err(Reject::Unsupported);
    }
    // Parsing a localhost or registrable-suffix request is not permission: Policy
    // still decides localhost HTTP opt-in and exact-vs-interactive RP admission.
    crate::policy::validate_interactive_origin(&data.origin, rp, true)?;
    Ok(data.origin)
}

#[cfg(windows)]
impl Prepared {
    pub(crate) fn into_native(self) -> crate::NativeRequest {
        use anyremote_windows_webauthn as w;
        let attachment = match self.options.attachment {
            0 => w::Attachment::Any,
            1 => w::Attachment::Platform,
            2 => w::Attachment::CrossPlatform,
            _ => unreachable!(),
        };
        let user_verification = match self.options.verification {
            1 => w::UserVerification::Required,
            2 => w::UserVerification::Preferred,
            3 => w::UserVerification::Discouraged,
            _ => unreachable!(),
        };
        let timeout = std::time::Duration::from_millis(u64::from(self.summary.timeout_ms));
        match self.operation {
            Operation::Create {
                rp_name,
                user_id,
                user_name,
                display_name,
                algorithms,
                exclude,
                cred_protect,
                hmac_secret,
                min_pin_length,
                cred_blob,
            } => crate::NativeRequest::Create(w::CreateRequest {
                rp: w::RelyingParty {
                    id: self.summary.rp_id,
                    name: rp_name,
                },
                user: w::User {
                    id: user_id,
                    name: user_name,
                    display_name,
                },
                client_data_json: self.client_data,
                algorithms,
                options: w::CreationOptions {
                    attachment,
                    user_verification,
                    resident_key: match self.options.resident {
                        0 => w::ResidentKey::Discouraged,
                        1 => w::ResidentKey::Required,
                        2 => w::ResidentKey::Preferred,
                        _ => unreachable!(),
                    },
                    attestation: match self.options.attestation {
                        1 => w::Attestation::None,
                        2 => w::Attestation::Indirect,
                        3 => w::Attestation::Direct,
                        _ => unreachable!(),
                    },
                    credential_protection: cred_protect.map(|level| match level {
                        1 => w::CredentialProtection::UserVerificationOptional,
                        2 => w::CredentialProtection::UserVerificationOptionalWithCredentialIdList,
                        3 => w::CredentialProtection::UserVerificationRequired,
                        _ => unreachable!(),
                    }),
                    hmac_secret,
                    min_pin_length,
                    cred_blob,
                    exclude_credentials: exclude
                        .into_iter()
                        .map(|c| w::CredentialDescriptor {
                            id: c.id,
                            transports: c.transports,
                        })
                        .collect(),
                    timeout,
                },
            }),
            Operation::Get { allow } => crate::NativeRequest::Get(w::GetRequest {
                rp_id: self.summary.rp_id,
                client_data_json: self.client_data,
                allow_credentials: allow
                    .into_iter()
                    .map(|c| w::CredentialDescriptor {
                        id: c.id,
                        transports: c.transports,
                    })
                    .collect(),
                user_verification,
                attachment,
                timeout,
            }),
        }
    }
}
