//! Which settings git may take from a repository's own configuration.
//!
//! Somebody else may write that configuration, so nothing in it counts
//! unless it is listed here. A listed setting starts no program, names no
//! file outside the repository and does not redirect network traffic, or git
//! does not read it in the commands this server runs. A few others get a
//! value known to be harmless (the operator's own, when there is one). Every
//! other setting refuses the run, one git learns later included.

use std::collections::HashSet;
use std::sync::LazyLock;

/// One line of `git config --list --show-scope`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigEntry {
    pub scope: String,
    pub key: String,
    pub value: String,
}

/// `git config --list --show-scope -z` as entries: records are
/// `scope NUL key LF value NUL` (a bare key has no LF). Keys lower-cased as git
/// normalises them (section and variable; a subsection kept as written).
///
/// `-z` is required: in the line-based listing a value containing a newline
/// (`"x\nglobal\tcredential.helper=…"` in `.git/config`) forges a whole
/// operator-scope line, which [`judge`] then puts back as the operator's own
/// program. Node's line parser has the same flaw.
#[must_use]
pub fn parse_config_listing(listing: &str) -> Vec<ConfigEntry> {
    let mut parts = listing.split('\0');
    let mut out = Vec::new();
    while let (Some(scope), Some(kv)) = (parts.next(), parts.next()) {
        let (key, value) = kv.split_once('\n').unwrap_or((kv, ""));
        if scope.is_empty() || key.is_empty() {
            continue;
        }
        out.push(ConfigEntry {
            scope: scope.to_owned(),
            key: lower_key(key),
            value: value.to_owned(),
        });
    }
    out
}

fn lower_key(key: &str) -> String {
    match split(key) {
        (section, Some(sub), name) => {
            format!("{}.{sub}.{}", section.to_lowercase(), name.to_lowercase())
        }
        _ => key.to_lowercase(),
    }
}

/// `section.subsection.name`; the subsection may hold dots.
fn split(key: &str) -> (&str, Option<&str>, &str) {
    let Some((section, rest)) = key.split_once('.') else {
        return (key, None, "");
    };
    match rest.rsplit_once('.') {
        Some((sub, name)) => (section, Some(sub), name),
        None => (section, None, rest),
    }
}

impl ConfigEntry {
    /// Written in the repository: anything but the operator's files and the
    /// `-c` options of the run itself.
    #[must_use]
    pub fn in_repository(&self) -> bool {
        !self.operator() && self.scope != "command"
    }

    fn operator(&self) -> bool {
        self.scope == "system" || self.scope == "global"
    }

    /// `include.path` or `includeIf.<condition>.path`.
    #[must_use]
    pub fn is_include(&self) -> bool {
        matches!(split(&self.key), ("include" | "includeif", _, _))
    }
}

/// Sections git does not read in the commands this server runs, or only for
/// how it prints: other tools, editors, and git's own interactive commands.
/// An alias cannot replace a command git has itself, and no other is run.
const UNUSED_SECTIONS: &[&str] = &[
    "advice",
    "alias",
    "bash",
    "blame",
    "browser",
    "color",
    "column",
    "difftool",
    "gitbutler",
    "gitcvs",
    "gitflow",
    "github",
    "gitk",
    "gitlens",
    "gitweb",
    "gui",
    "guitool",
    "help",
    "hub",
    "imap",
    "instaweb",
    "man",
    "mergetool",
    "oh-my-zsh",
    "sendemail",
    "svn",
    "svn-remote",
];

/// Settings taken as they are, `*` for a subsection.
const ACCEPTED: &[&str] = &[
    "am.keepcr am.threeway apply.ignorewhitespace apply.whitespace",
    "author.email author.name committer.email committer.name user.email user.name user.useconfigonly",
    "branch.autosetupmerge branch.autosetuprebase branch.sort",
    "branch.*.description branch.*.merge branch.*.pushremote branch.*.remote",
    // `gh`, VS Code, its GitHub extension and GitLens.
    "branch.*.gh-merge-base branch.*.vscode-merge-base branch.*.github-pr-owner-number",
    "branch.*.gk-associated-issues branch.*.gk-last-accessed branch.*.gk-last-modified",
    "branch.*.gk-merge-base branch.*.gk-merge-target branch.*.gk-merge-target-user",
    "checkout.defaultremote checkout.guess checkout.thresholdforparallelism checkout.workers",
    "clean.requireforce clone.defaultremotename",
    "commit.cleanup commit.status",
    "commitgraph.generationversion commitgraph.maxnewfilters commitgraph.readchangedpaths",
    "core.abbrev core.autocrlf core.bare core.bigfilethreshold core.checkroundtripencoding",
    "core.checkstat core.commitgraph core.compression",
    "core.createobject core.deltabasecachelimit core.disambiguate core.eol core.filemode",
    "core.filesreflocktimeout core.fscache core.fsync core.fsyncmethod core.fsyncobjectfiles",
    "core.hidedotfiles core.ignorecase core.ignorestat core.logallrefupdates core.longpaths",
    "core.loosecompression core.maxtreedepth core.multipackindex core.notesref",
    "core.packedgitlimit core.packedgitwindowsize core.packedrefstimeout core.precomposeunicode",
    "core.preloadindex core.quotepath core.repositoryformatversion core.safecrlf",
    "core.sharedrepository core.sparsecheckout core.sparsecheckoutcone core.splitindex",
    "core.symlinks core.trustctime core.untrackedcache core.usereplacerefs",
    "core.warnambiguousrefs core.whitespace",
    // Always set for the run itself.
    "core.editor core.fsmonitor core.hookspath core.pager diff.submodule gc.auto",
    "maintenance.auto sequence.editor",
    "diff.algorithm diff.autorefreshindex diff.colormoved diff.colormovedws diff.context",
    "diff.dirstat diff.dstprefix diff.guitool diff.ignoresubmodules diff.indentheuristic",
    "diff.interhunkcontext diff.mnemonicprefix diff.noprefix diff.relative diff.renamelimit",
    "diff.renames diff.srcprefix diff.statgraphwidth diff.statnamewidth",
    "diff.suppressblankempty diff.tool diff.trustexitcode diff.wordregex",
    "diff.wserrorhighlight",
    "diff.*.algorithm diff.*.binary diff.*.cachetextconv diff.*.funcname diff.*.wordregex",
    "diff.*.xfuncname",
    "extensions.compatobjectformat extensions.noop extensions.objectformat",
    "extensions.partialclone extensions.preciousobjects",
    "extensions.relativeworktrees extensions.worktreeconfig",
    "feature.experimental feature.manyfiles",
    "fetch.all fetch.fsckobjects fetch.negotiationalgorithm fetch.output fetch.parallel",
    "fetch.prune fetch.prunetags fetch.showforcedupdates fetch.unpacklimit fetch.writecommitgraph",
    "format.pretty format.signoff format.subjectprefix",
    "gc.aggressivedepth gc.aggressivewindow gc.autodetach gc.autopacklimit gc.bigpackthreshold",
    "gc.cruftpacks gc.logexpiry gc.maxcruftsize gc.packrefs gc.pruneexpire gc.reflogexpire",
    "gc.reflogexpireunreachable gc.rerereresolved gc.rerereunresolved gc.worktreepruneexpire",
    "gc.writecommitgraph gc.*.reflogexpire gc.*.reflogexpireunreachable",
    "gpg.mintrustlevel",
    "i18n.commitencoding i18n.filesencoding i18n.logoutputencoding",
    "index.recordendofindexentries index.recordoffsettable index.skiphash index.sparse",
    "index.threads index.version init.defaultbranch interactive.singlekey",
    // git-lfs reads these; its URLs and transfer programs are not accepted.
    "lfs.repositoryformatversion lfs.allowincompletepush lfs.concurrenttransfers",
    "lfs.fetchexclude lfs.fetchinclude lfs.locksverify lfs.*.access lfs.*.locksverify",
    "log.abbrevcommit log.date log.decorate log.diffmerges log.excludedecoration log.follow",
    "log.graphcolors log.initialdecorationset log.mailmap log.showroot",
    "maintenance.autodetach maintenance.strategy maintenance.*.auto maintenance.*.enabled",
    "maintenance.*.schedule",
    "merge.autostash merge.branchdesc merge.conflictstyle merge.default merge.defaulttoupstream",
    "merge.directoryrenames merge.ff merge.guitool merge.log merge.renamelimit merge.renames",
    "merge.renormalize merge.stat merge.suppressdest merge.tool merge.verbosity",
    "merge.*.name merge.*.recursive",
    "notes.displayref notes.mergestrategy notes.rewritemode notes.rewriteref",
    "pack.allowpackreuse pack.compression pack.deltacachelimit pack.deltacachesize pack.depth",
    "pack.indexversion pack.packsizelimit pack.readreverseindex pack.threads pack.usebitmaps",
    "pack.usesparse pack.window pack.windowmemory pack.writebitmaphashcache",
    "pack.writebitmaplookuptable pack.writereverseindex",
    "protocol.version pull.ff",
    "push.autosetupremote push.default push.followtags push.negotiate push.pushoption",
    "push.useforceifincludes",
    "rebase.abbreviatecommands rebase.autosquash rebase.autostash rebase.forkpoint",
    "rebase.missingcommitscheck rebase.rebasemerges",
    "rebase.reschedulefailedexec rebase.stat rebase.updaterefs",
    "receive.advertiseatomic receive.advertisepushoptions receive.autogc",
    "receive.denycurrentbranch receive.denydeletecurrent receive.denydeletes",
    "receive.denynonfastforwards receive.fsckobjects receive.hiderefs receive.keepalive",
    "receive.maxinputsize receive.shallowupdate receive.unpacklimit receive.updateserverinfo",
    "remote.pushdefault",
    "remote.*.fetch remote.*.followremotehead remote.*.gh-resolved remote.*.mirror",
    "remote.*.partialclonefilter remote.*.promisor remote.*.prune remote.*.prunetags",
    "remote.*.push remote.*.pushurl remote.*.skipdefaultupdate remote.*.skipfetchall",
    "remote.*.tagopt remote.*.url",
    "rerere.autoupdate rerere.enabled",
    "repack.packkeptobjects repack.usedeltabaseoffset repack.usedeltaislands repack.writebitmaps",
    // git reads this one only from the operator's files.
    "safe.barerepository safe.directory",
    "splitindex.maxpercentchange splitindex.sharedindexexpire",
    "stash.showincludeuntracked stash.showpatch stash.showstat",
    "status.aheadbehind status.branch status.displaycommentprefix status.relativepaths",
    "status.renamelimit status.renames status.short status.showstash status.showuntrackedfiles",
    "submodule.active submodule.alternateerrorstrategy submodule.alternatelocation",
    "submodule.fetchjobs submodule.propagatebranches",
    "submodule.*.active submodule.*.branch submodule.*.fetchrecursesubmodules",
    "submodule.*.ignore submodule.*.shallow submodule.*.url",
    "tag.sort transfer.advertisesid transfer.credentialsinurl transfer.fsckobjects",
    "transfer.hiderefs transfer.unpacklimit",
    "uploadpack.allowanysha1inwant uploadpack.allowfilter uploadpack.allowreachablesha1inwant",
    "uploadpack.allowtipsha1inwant uploadpack.hiderefs uploadpack.keepalive",
    "versionsort.suffix worktree.guessremote worktree.userelativepaths",
];

/// Settings that get the operator's value, else this harmless one.
const REPLACED: &[(&str, &str)] = &[
    ("commit.gpgsign", "false"),
    ("commit.template", "/dev/null"),
    ("commit.verbose", "false"),
    ("core.askpass", ""),
    // What starts a comment decides which lines of a rebase are steps.
    ("core.commentchar", "#"),
    ("core.commentstring", "#"),
    ("core.attributesfile", "/dev/null"),
    ("core.excludesfile", "/dev/null"),
    ("core.protecthfs", "true"),
    ("core.protectntfs", "true"),
    ("core.sshcommand", "ssh"),
    ("diff.*.textconv", "cat"),
    // Only for a diff without `--no-ext-diff`, and none is started here.
    ("diff.*.command", "true"),
    ("diff.external", "true"),
    ("diff.orderfile", "/dev/null"),
    ("fetch.recursesubmodules", "false"),
    // A filter without its parts is absent.
    ("filter.*.clean", ""),
    ("filter.*.process", ""),
    ("filter.*.required", "false"),
    ("filter.*.smudge", ""),
    ("gpg.format", "openpgp"),
    ("gpg.openpgp.program", "gpg"),
    ("gpg.program", "gpg"),
    ("gpg.ssh.allowedsignersfile", "/dev/null"),
    ("gpg.ssh.program", "ssh-keygen"),
    ("gpg.ssh.revocationfile", "/dev/null"),
    ("gpg.x509.program", "gpgsm"),
    ("interactive.difffilter", ""),
    ("log.showsignature", "false"),
    ("mailmap.file", "/dev/null"),
    ("merge.*.driver", ""),
    ("merge.verifysignatures", "false"),
    ("push.gpgsign", "false"),
    // Part of the list of steps: `%n` in it starts one, `exec` included.
    ("rebase.instructionformat", "%s"),
    ("push.recursesubmodules", "no"),
    ("status.submodulesummary", "false"),
    ("submodule.recurse", "false"),
    ("tag.forcesignannotated", "false"),
    ("tag.gpgsign", "false"),
];

type Harmless = fn(&str) -> bool;

/// Settings accepted for some values, replaced for the others.
const BY_VALUE: &[(&str, &str, Harmless)] = &[
    ("branch.*.mergeoptions", "", plain_merge_options),
    ("branch.*.rebase", "false", not_interactive),
    ("pull.rebase", "false", not_interactive),
    ("submodule.*.update", "checkout", |v| {
        matches!(v, "checkout" | "rebase" | "merge" | "none")
    }),
    // A key's name, not the path of a key file.
    ("user.signingkey", "", |v| {
        !v.contains(['/', '\\', '~', ':']) && !v.starts_with('-')
    }),
];

/// Sections that only matter to a run that uses the network: git does not
/// act on them in any other, and refuses to connect there ([`super`]).
const NETWORK_SECTIONS: &[&str] = &[
    "credential",
    "http",
    "https",
    "protocol",
    "remotes",
    "ssh",
    "url",
];
const NETWORK: &[&str] = &["remote.*.proxy remote.*.proxyauthmethod fetch.bundleuri"];

/// Of [`NETWORK_SECTIONS`], what a run on the network may take.
const NETWORK_ACCEPTED: &[&str] = &[
    "credential.usehttppath credential.username credential.*.usehttppath credential.*.username",
    "http.lowspeedlimit http.lowspeedtime http.maxrequests http.minsessions http.postbuffer",
    "http.version",
];

fn plain_merge_options(value: &str) -> bool {
    value.split_whitespace().all(|option| {
        matches!(
            option,
            "--ff"
                | "--no-ff"
                | "--ff-only"
                | "--commit"
                | "--no-commit"
                | "--squash"
                | "--no-squash"
                | "--stat"
                | "--no-stat"
                | "--log"
                | "--no-log"
                | "--signoff"
                | "--no-signoff"
        )
    })
}

/// git rebases without asking for anything but these two values.
fn not_interactive(value: &str) -> bool {
    !matches!(
        value.trim().to_ascii_lowercase().as_str(),
        "i" | "interactive"
    )
}

/// A token sent to the server the setting is for, as CI checkouts store it.
fn authorization_header(value: &str) -> bool {
    value.is_empty()
        || (!value.contains(char::is_control)
            && value
                .split_once(':')
                .is_some_and(|(name, _)| name.eq_ignore_ascii_case("authorization")))
}

fn words(lines: &'static [&'static str]) -> HashSet<&'static str> {
    lines.iter().flat_map(|l| l.split(' ')).collect()
}
static ACCEPTED_KEYS: LazyLock<HashSet<&str>> = LazyLock::new(|| words(ACCEPTED));
static NETWORK_KEYS: LazyLock<HashSet<&str>> = LazyLock::new(|| words(NETWORK));
static NETWORK_ACCEPTED_KEYS: LazyLock<HashSet<&str>> = LazyLock::new(|| words(NETWORK_ACCEPTED));

enum Verdict {
    Accept,
    /// Give it the operator's value, else this one.
    Replace(&'static str),
    /// The operator's list of credential helpers counts, no other.
    Helpers,
    Refuse,
}

fn verdict(key: &str, values: &[&str], network: bool) -> Verdict {
    let (section, sub, name) = split(key);
    let any = sub.map(|_| format!("{section}.*.{name}"));
    let is = |wanted: &str| wanted == key || any.as_deref() == Some(wanted);
    let listed =
        |set: &HashSet<&str>| set.contains(key) || any.as_deref().is_some_and(|k| set.contains(k));
    if listed(&ACCEPTED_KEYS) || UNUSED_SECTIONS.contains(&section) {
        return Verdict::Accept;
    }
    if section == "credential" && name == "helper" {
        return Verdict::Helpers;
    }
    // A newer git also takes the address of another ref store.
    if key == "extensions.refstorage" && values.iter().all(|v| matches!(*v, "files" | "reftable")) {
        return Verdict::Accept;
    }
    if let Some((_, neutral)) = REPLACED.iter().find(|(k, _)| is(k)) {
        return Verdict::Replace(neutral);
    }
    if let Some((_, neutral, harmless)) = BY_VALUE.iter().find(|(k, ..)| is(k)) {
        return if values.iter().all(|v| harmless(v)) {
            Verdict::Accept
        } else {
            Verdict::Replace(neutral)
        };
    }
    // `pager.<command>` can name one; no run of the server has a pager.
    if section == "pager" || (section == "trailer" && !matches!(name, "cmd" | "command")) {
        return Verdict::Accept;
    }
    if (NETWORK_SECTIONS.contains(&section) || listed(&NETWORK_KEYS))
        && (!network
            || listed(&NETWORK_ACCEPTED_KEYS)
            || (is("http.sslverify") || is("http.*.sslverify"))
                && values.iter().all(|v| *v == "true")
            || (is("http.extraheader") || is("http.*.extraheader"))
                && values.iter().all(|v| authorization_header(v)))
    {
        return Verdict::Accept;
    }
    Verdict::Refuse
}

/// Whether the operator has a filter that writes files into a checkout. One
/// such as Git LFS connects by itself, with the settings git has for that.
#[must_use]
pub fn operator_filter(entries: &[ConfigEntry]) -> bool {
    entries
        .iter()
        .any(|e| e.operator() && matches!(split(&e.key), ("filter", _, "process" | "smudge")))
}

/// The `-c` options for a run in a repository with this configuration;
/// `network`: the run may connect to a remote.
///
/// # Errors
/// The settings of the repository that are not accepted.
pub fn judge(entries: &[ConfigEntry], network: bool) -> Result<Vec<String>, Vec<String>> {
    let mut args = Vec::new();
    let mut set = |key: &str, value: &str| {
        args.push("-c".to_owned());
        args.push(format!("{key}={value}"));
    };
    let mut refused = Vec::new();
    let mut done = HashSet::new();
    let mut helpers = false;
    for e in entries.iter().filter(|e| e.in_repository()) {
        let key = e.key.as_str();
        if !done.insert(key) {
            continue;
        }
        let values: Vec<&str> = entries
            .iter()
            .filter(|x| x.in_repository() && x.key == key)
            .map(|x| x.value.as_str())
            .collect();
        match verdict(key, &values, network) {
            Verdict::Accept => {}
            // `-c` cannot spell a name that holds `=` or is not UTF-8.
            Verdict::Replace(_) if key.contains(['=', char::REPLACEMENT_CHARACTER]) => {
                refused.push(key.to_owned());
            }
            Verdict::Replace(neutral) => {
                let own = entries.iter().rfind(|x| x.operator() && x.key == key);
                set(key, own.map_or(neutral, |x| x.value.as_str()));
            }
            Verdict::Helpers => helpers = true,
            Verdict::Refuse => refused.push(key.to_owned()),
        }
    }
    if helpers {
        // One list for every URL: an empty value ends it, whatever URL the
        // repository's was for, and the operator's follow in their order.
        set("credential.helper", "");
        for e in entries.iter().filter(|e| e.operator()) {
            if matches!(split(&e.key), ("credential", _, "helper")) {
                set(&e.key, &e.value);
            }
        }
    }
    if refused.is_empty() {
        Ok(args)
    } else {
        Err(refused)
    }
}

/// What a caller is told about settings [`judge`] did not accept.
#[must_use]
pub fn refusal(keys: &[String]) -> String {
    format!(
        "The repository's own git configuration sets {}, which is not on the list of settings accepted from a repository; git was not run in it. Remove it there, or set it in your own git configuration.",
        keys.join(", ")
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(scope: &str, key: &str, value: &str) -> ConfigEntry {
        ConfigEntry {
            scope: scope.into(),
            key: lower_key(key),
            value: value.into(),
        }
    }

    fn local(lines: &str) -> Vec<ConfigEntry> {
        lines
            .lines()
            .map(|l| {
                let (key, value) = l.trim().split_once('=').unwrap();
                entry("local", key, value)
            })
            .collect()
    }

    #[test]
    fn ordinary_repositories_are_accepted_unchanged() {
        let ordinary = "core.repositoryFormatVersion=1
            core.bare=false
            extensions.worktreeConfig=true
            extensions.refStorage=reftable
            remote.origin.url=https://github.com/a/b.git
            remote.origin.fetch=+refs/heads/*:refs/remotes/origin/*
            remote.upstream.gh-resolved=base
            branch.feature/a.b.remote=origin
            branch.main.vscode-merge-base=origin/main
            branch.main.gh-merge-base=main
            branch.main.mergeOptions=--no-ff
            branch.main.rebase=true
            user.signingKey=0xABCDEF
            submodule.lib.url=../lib
            submodule.lib.update=rebase
            lfs.repositoryFormatVersion=0
            lfs.https://github.com/a/b.git/info/lfs.access=basic
            alias.st=!anything
            color.ui=auto
            gui.geometry=1x1
            advice.detachedHead=false
            rerere.enabled=true
            pager.log=less";
        assert_eq!(judge(&local(ordinary), true), Ok(vec![]));
    }

    #[test]
    fn a_setting_that_is_not_listed_is_refused_by_name() {
        for key in [
            "include.path",
            "includeIf.gitdir:/x.path",
            "remote.r.uploadPack",
            "remote.r.vcs",
            "core.gitProxy",
            "core.worktree",
            "core.unknown",
            "gc.recentObjectsHook",
            "extensions.refStorage",
            "pull.twohead",
            "hook.h.command",
            "trailer.t.cmd",
            "lfs.url",
            "lfs.customTransfer.t.path",
            "unknown.key",
            "gpg.other.program",
        ] {
            for network in [false, true] {
                let entries = [entry("worktree", key, "x")];
                assert_eq!(judge(&entries, network), Err(vec![lower_key(key)]), "{key}");
                assert!(judge(&[entry("global", key, "x")], network).is_ok());
            }
        }
        // Without the network git does not act on these.
        for (key, value) in [
            ("http.cookieFile", "/x"),
            ("http.proxy", "p"),
            ("http.https://h/.extraHeader", "Host: other"),
            ("http.sslVerify", "false"),
            ("url.a.insteadOf", "b"),
            ("protocol.file.allow", "always"),
            ("credential.useragent", "x"),
            ("remote.r.proxy", "p"),
            ("ssh.variant", "simple"),
        ] {
            let entries = [entry("local", key, value)];
            assert!(judge(&entries, true).is_err(), "{key}");
            assert_eq!(judge(&entries, false), Ok(vec![]), "{key}");
        }
        let token = [entry(
            "local",
            "http.https://h/.extraheader",
            "AUTHORIZATION: basic eA==",
        )];
        assert_eq!(judge(&token, true), Ok(vec![]));
    }

    #[test]
    fn a_replaced_setting_gets_the_operators_value_or_a_harmless_one() {
        let mut entries = local(
            "core.sshCommand=x
            filter.lfs.required=true
            branch.main.mergeOptions=--no-ff -F file
            pull.rebase= Interactive
            user.signingKey=/a/key
            submodule.a.update=!x
            diff.external=x
            diff.d.textconv=x
            rebase.instructionFormat=%nexec x",
        );
        assert_eq!(
            judge(&entries, false).unwrap().join(" "),
            "-c core.sshcommand=ssh -c filter.lfs.required=false -c branch.main.mergeoptions= \
             -c pull.rebase=false -c user.signingkey= -c submodule.a.update=checkout \
             -c diff.external=true -c diff.d.textconv=cat \
             -c rebase.instructionformat=%s"
        );
        entries.truncate(1);
        entries.push(entry("system", "core.sshcommand", "first"));
        entries.push(entry("global", "core.sshcommand", "own"));
        assert_eq!(
            judge(&entries, true).unwrap(),
            ["-c", "core.sshcommand=own"]
        );
        // A name no option can spell.
        for name in ["x=y", "\u{fffd}"] {
            let key = format!("filter.{name}.clean");
            let entries = [entry("local", &key, "x")];
            assert_eq!(judge(&entries, false), Err(vec![key]));
        }
    }

    #[test]
    fn the_operators_credential_helpers_stay() {
        let entries = [
            entry("system", "credential.helper", "a"),
            entry("global", "credential.https://h.helper", "b"),
            entry("local", "credential.https://other.helper", ""),
            entry("worktree", "credential.helper", "x"),
        ];
        assert_eq!(
            judge(&entries, true).unwrap(),
            [
                "-c",
                "credential.helper=",
                "-c",
                "credential.helper=a",
                "-c",
                "credential.https://h.helper=b"
            ]
        );
        assert_eq!(judge(&entries[..2], true), Ok(vec![]));
    }
}
