//! `octipus://new?prompt=&role=&skill=&workspace=` opens a new chat with a
//! draft. Anyone can make such a link (a web page, an e-mail), so that is all
//! it can do: these four values go to the web app's own `/chat?new=1`, which
//! puts the text into the composer, unsent, with hidden characters taken out.

use std::sync::{Mutex, PoisonError};

use tauri::{AppHandle, Emitter as _, Manager as _, State, Url};

const PARAMS: [&str; 4] = ["prompt", "role", "skill", "workspace"];
const MAX_LINK: usize = 64 * 1024;

/// The page of the latest link, until the web app takes it: a link that starts
/// the app arrives before its page listens.
#[derive(Default)]
pub struct Pending(Mutex<Option<String>>);

/// The page a link opens; `None` for anything but a new chat.
pub fn page(link: &Url) -> Option<String> {
    if link.scheme() != "octipus"
        || link.host_str() != Some("new")
        || !matches!(link.path(), "" | "/")
        || link.as_str().len() > MAX_LINK
    {
        return None;
    }
    let mut page = Url::parse("http://localhost/chat?new=1").ok()?;
    for name in PARAMS {
        if let Some((_, value)) = link.query_pairs().find(|(key, _)| key == name) {
            page.query_pairs_mut().append_pair(name, &value);
        }
    }
    Some(format!("{}?{}", page.path(), page.query()?))
}

/// Keep the page of a link and bring the app forward to open it.
pub fn open(app: &AppHandle, links: &[Url]) {
    let Some(page) = links.iter().find_map(page) else {
        log::warn!("ignored a link that does not open a new chat");
        return;
    };
    *app.state::<Pending>()
        .0
        .lock()
        .unwrap_or_else(PoisonError::into_inner) = Some(page);
    crate::companion::show_main(app);
    if let Err(e) = app.emit_to(crate::companion::MAIN_WINDOW, "deep-link:open", ()) {
        log::warn!("could not tell the page about a link: {e}");
    }
}

#[tauri::command]
pub fn take_link(pending: State<'_, Pending>) -> Option<String> {
    pending
        .0
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .take()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn opens(link: &str) -> Option<String> {
        page(&Url::parse(link).expect("a URL"))
    }

    #[test]
    fn a_new_chat_link_keeps_its_four_values_and_nothing_else() {
        assert_eq!(
            opens("octipus://new?prompt=Sum%20it%20up%26more&role=researcher&skill=Review&workspace=w1&send=1&session=s1"),
            Some("/chat?new=1&prompt=Sum+it+up%26more&role=researcher&skill=Review&workspace=w1".into())
        );
        assert_eq!(opens("octipus://new"), Some("/chat?new=1".into()));
    }

    #[test]
    fn any_other_link_opens_nothing() {
        for link in [
            "octipus://settings",
            "octipus://new/../../settings",
            "octipus://new/x?prompt=a",
            "octipus:new?prompt=a",
            "https://new?prompt=a",
        ] {
            assert_eq!(opens(link), None, "{link}");
        }
        let long = format!("octipus://new?prompt={}", "a".repeat(MAX_LINK));
        assert_eq!(opens(&long), None);
    }
}
