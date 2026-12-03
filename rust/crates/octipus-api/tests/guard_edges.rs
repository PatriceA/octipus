//! Boundary matrix for the native pipeline's pure guards. No DB or process state.
use axum::http::{Method, StatusCode};
use octipus_api::pipeline::{Credential, Principal, User, guards};
use serde_json::json;

fn member(admin: bool) -> Principal {
    Principal {
        user: Some(User {
            id: "guard-test-user".into(),
            username: "member".into(),
            is_admin: admin,
            scopes: vec![],
            credential: Credential::ApiToken,
            actor_user_id: None,
        }),
        workspace: None,
    }
}

#[test]
fn protected_methods_require_auth_but_preflight_is_public() {
    for method in [
        Method::GET,
        Method::HEAD,
        Method::POST,
        Method::PUT,
        Method::PATCH,
        Method::DELETE,
    ] {
        for path in ["/api/notifications", "/v1/chat/completions"] {
            assert_eq!(
                guards::auth_guard(&method, path, &Principal::ANONYMOUS),
                Some((
                    StatusCode::UNAUTHORIZED,
                    json!({"error": "Authentication required"})
                ))
            );
            assert_eq!(guards::auth_guard(&method, path, &member(false)), None);
            assert_eq!(guards::auth_guard(&method, path, &member(true)), None);
        }
    }
    assert_eq!(
        guards::auth_guard(
            &Method::OPTIONS,
            "/api/notifications",
            &Principal::ANONYMOUS
        ),
        None
    );
}

#[test]
fn form_public_methods_do_not_expose_delete_or_nested_routes() {
    for method in [Method::GET, Method::POST] {
        assert_eq!(
            guards::auth_guard(&method, "/api/forms/token", &Principal::ANONYMOUS),
            None
        );
    }
    for (method, path) in [
        (Method::DELETE, "/api/forms/token"),
        (Method::PUT, "/api/forms/token"),
        (Method::GET, "/api/forms/"),
        (Method::POST, "/api/forms/token/submit"),
    ] {
        assert_eq!(
            guards::auth_guard(&method, path, &Principal::ANONYMOUS).map(|r| r.0),
            Some(StatusCode::UNAUTHORIZED)
        );
    }
}

#[test]
fn module_guards_match_segment_boundaries_and_exact_module_names() {
    for (module, prefix) in [
        ("business", "/api/cases"),
        ("mail", "/api/mail"),
        ("scan-folders", "/api/scan-folders"),
        ("protection", "/api/protection"),
        ("recall", "/api/context-hooks"),
        ("inbox", "/api/calendar"),
        ("artifacts", "/api/artifacts"),
        ("voice", "/api/voice"),
        ("channels", "/api/channels"),
    ] {
        for path in [prefix.to_owned(), format!("{prefix}/child")] {
            let denied = guards::module_off(&path, &[format!("{module}-other")]);
            assert_eq!(
                denied,
                Some((
                    StatusCode::NOT_FOUND,
                    json!({"error":"Not found", "code":"module_off", "module":module})
                ))
            );
            assert_eq!(guards::module_off(&path, &[module.into()]), None);
        }
        assert_eq!(guards::module_off(&format!("{prefix}-other"), &[]), None);
    }
}

#[test]
fn encoded_paths_cover_reserved_unicode_malformed_and_unreserved_bytes() {
    for path in [
        "/api/%", "/api/%2", "/api/%gg", "/api/%41", "/api/%7a", "/api/%2E", "/api/%5f",
        "/api/%7E", "/api/%-1",
    ] {
        assert!(guards::is_non_canonical_path(path), "{path}");
    }
    for path in [
        "/api/notifications",
        "/api/%2F",
        "/api/%25",
        "/api/%20",
        "/api/%C3%A4",
        "/api/ä",
    ] {
        assert!(!guards::is_non_canonical_path(path), "{path}");
    }
}
