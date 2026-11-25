//! Prints security artifacts made by this crate as JSON, for
//! `conformance/test/security.test.ts` to verify with the Node code.
//! Reads `MASTER_KEY`, `JWT_SECRET` and `ARTIFACT_TOKEN_SECRET` from the
//! environment; everything else is fixed below.

use octipus_security::artifact_token::{self, ArtifactClaims, ArtifactTokenKey};
use octipus_security::vault::{VaultKeyRow, VaultKeys};
use octipus_security::{crypto, password, tokens, totp};
use serde_json::{Value, json};

const USER: &str = "00000000-0000-4000-8000-000000000001";
const SPACE: &str = "00000000-0000-4000-8000-000000000002";

fn token_boundaries() -> (Vec<Value>, Vec<Value>) {
    let api_shapes = [
        "", "\n", "\r", "\r\n", "\u{2028}", "\u{2029}", "\n\n", "=", "ä",
    ]
    .into_iter()
    .map(|suffix| {
        let value = format!("octi_{}{suffix}", "a".repeat(32));
        json!({ "valid": tokens::looks_like_api_token(&value), "value": value })
    })
    .collect();
    let protocols = [
        "https",
        " HTTPS , http",
        "\u{0085}https\u{0085}",
        "http,https",
        ",https",
    ]
    .into_iter()
    .map(|value| json!({ "value": value, "https": tokens::request_is_https(Some(value), false) }))
    .collect();
    (api_shapes, protocols)
}

fn base64_vectors() -> Vec<Value> {
    [
        "a\u{147}k",
        "aG\u{13D}k",
        "a\u{120}Gk",
        "aG\u{1F600}k",
        "aGk\u{12B}",
        "\u{C1}aGk",
        "aG\u{100}k",
        "a\u{FF0B}Gk\u{2F}w",
        "aGk\u{FF1D}x",
        " -_8\n",
    ]
    .into_iter()
    .map(|value| json!({ "value": value, "bytes": crypto::node_base64_decode(value) }))
    .collect()
}

fn totp_artifacts(master: &str) -> Result<Value, octipus_security::SecurityError> {
    let record = totp::TotpRecord::generate()?;
    let key = totp::record_key(master.as_bytes());
    let codes: Vec<Value> = [0, 29, 30, 59, 1_767_225_600, 20_000_000_000]
        .into_iter()
        .map(|epoch| json!({ "epoch": epoch, "code": totp::generate_code(&record.secret, epoch) }))
        .collect();
    Ok(json!({
        "record": record,
        "column": record.encrypt(&key)?,
        "codes": codes,
        "uri": totp::otpauth_url("Octipus QA", "qa+🔐@example.test", &record.secret),
    }))
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let env = |k: &str| std::env::var(k).map_err(|_| format!("{k} is not set"));
    let (master, jwt, token_secret) = (
        env("MASTER_KEY")?,
        env("JWT_SECRET")?,
        env("ARTIFACT_TOKEN_SECRET")?,
    );
    let keys = VaultKeys::new(&master)?;

    let rows = [
        ("user", USER, None, "sk-rust-user-secret"),
        ("system", "system", None, "rust system secret"),
        ("workspace", SPACE, Some(SPACE), "{\"json\":\"value\"}"),
        ("space", USER, Some(SPACE), "pässwörd ✓ 🔐 from rust"),
        ("user", USER, None, " \u{FEFF}trimmed by both\n"),
        ("user", USER, None, ""),
        ("space", USER, Some(SPACE), "\u{0085}nul\0🔐\u{0085}"),
    ];
    let mut vault = Vec::new();
    for (scope, user_id, workspace_id, plaintext) in rows {
        let ct = keys.encrypt_for_row(
            VaultKeyRow {
                scope,
                user_id,
                workspace_id,
            },
            plaintext,
        )?;
        vault.push(json!({
            "row": { "scope": scope, "userId": user_id, "workspaceId": workspace_id },
            "plaintext": plaintext,
            "columns": {
                "encryptedValue": ct.encrypted_value,
                "encryptionIv": ct.encryption_iv,
                "encryptionAuthTag": ct.encryption_auth_tag,
                "keyVersion": ct.key_version,
            },
        }));
    }

    let hashes: Vec<Value> = [
        "correct horse battery staple",
        "Pässwört-🔐-123",
        "",
        "nul\0password",
    ]
    .into_iter()
    .map(|pw| {
        Ok::<_, octipus_security::SecurityError>(
            json!({ "password": pw, "hash": password::hash_password(pw)? }),
        )
    })
    .collect::<Result<_, _>>()?;

    let claims = |slid: Option<&str>| ArtifactClaims {
        aid: "00000000-0000-4000-8000-0000000000a1".into(),
        wid: SPACE.into(),
        iat: 1_767_225_600,
        exp: 4_102_444_800,
        slid: slid.map(str::to_owned),
    };
    let jwt_key = ArtifactTokenKey::resolve(None, Some(&jwt))?;
    let settings_key = ArtifactTokenKey::resolve(Some(&token_secret), Some(&jwt))?;
    let expired = ArtifactClaims {
        exp: 1_000,
        ..claims(None)
    };

    let session = tokens::generate_session_token()?;
    let api = tokens::generate_api_token()?;
    let (api_shapes, protocols) = token_boundaries();
    let out = json!({
        "vault": vault,
        "passwordHashes": hashes,
        "passwordEncryption": {
            "password": "rust-backup-password",
            "plaintext": "rust payload ✓",
            "data": crypto::encrypt_with_password("rust payload ✓", "rust-backup-password")?,
        },
        "artifactTokens": {
            "aid": "00000000-0000-4000-8000-0000000000a1",
            "jwtSecretPath": artifact_token::sign(&claims(Some("share-link-1")), &jwt_key)?,
            "jwtSecretPathNoSlid": artifact_token::sign(&claims(None), &jwt_key)?,
            "settingsSecretPath": artifact_token::sign(&claims(None), &settings_key)?,
            "expired": artifact_token::sign(&expired, &jwt_key)?,
        },
        "session": {
            "token": session,
            "cacheKey": tokens::session_cache_key(&session),
            "setCookieHttp": tokens::session_cookie(&session, false, Some(604_800)),
            "setCookieHttps": tokens::session_cookie(&session, true, Some(604_800)),
            "setCookieNoMaxAge": tokens::session_cookie(&session, false, None),
            "clearCookieHttp": tokens::clear_session_cookie(false),
            "clearCookieHttps": tokens::clear_session_cookie(true),
        },
        "apiToken": { "plaintext": api, "sha256": tokens::hash_api_token(&api) },
        "apiShapes": api_shapes,
        "protocols": protocols,
        "base64": base64_vectors(),
        "totp": totp_artifacts(&master)?,
    });
    println!("{out}");
    Ok(())
}
