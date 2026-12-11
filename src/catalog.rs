//! App catalog compiled into the binary (spike, carry#2). For each app: the tool it runs,
//! where that tool reads its config (env vars pointing into the exec dir), the login,
//! health and revoke commands, and whether its provider rotates refresh tokens.
//!
//! Paths are relative to the exec config root (`<exec dir>/cfg`). Only that tree is
//! written back to the bucket; HOME and TMPDIR are scratch and always wiped.

/// One env var the tool reads, pointing at a dir or a file under the config root.
#[derive(Debug, Clone, Copy)]
pub struct EnvPath {
    pub var: &'static str,
    pub rel: &'static str,
    pub is_dir: bool,
}

#[derive(Debug, Clone, Copy)]
pub struct Health {
    pub args: &'static [&'static str],
    /// Non-zero exit whose output contains one of these (case-insensitive) means
    /// "credentials present but rejected" (expired); any other non-zero means needs_login.
    pub expired_markers: &'static [&'static str],
}

/// What `app configure --stdin` accepts besides the generic `{"files": .., "env": ..}`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Configure {
    /// Raw token or `{"token": "...", "host": "github.com"}` -> gh/hosts.yml
    GhToken,
    /// `{"access_key_id", "secret_access_key", "session_token"?, "region"?}` -> aws/credentials + aws/config
    AwsKeys,
    /// Raw text is written to this file; JSON uses the generic form.
    RawFile(&'static str),
    /// Generic JSON form only.
    Files,
}

#[derive(Debug, Clone, Copy)]
pub struct App {
    pub name: &'static str,
    pub tool: &'static str,
    pub paths: &'static [EnvPath],
    /// Fixed env that keeps the tool non-interactive and its config tree quiet.
    pub fixed_env: &'static [(&'static str, &'static str)],
    /// Env vars that may be stored in the account state (secret values the tool reads from env).
    pub secret_env: &'static [&'static str],
    /// Paths (relative to the config root) the tool rewrites on every run that are not
    /// credentials (logs, caches, update checks). Never written back.
    pub ignore: &'static [&'static str],
    /// Seam for the login browser (xbrowser): the command it will drive. `{account}` is substituted.
    pub login: Option<&'static [&'static str]>,
    pub health: Option<Health>,
    /// Server-side revoke, where the tool has one. `{account}` is substituted.
    pub revoke: Option<&'static [&'static str]>,
    /// The provider rotates refresh tokens: a restored token is single-use, so the
    /// whole exec (restore .. write-back) holds the account lease.
    pub rotates: bool,
    /// Exit codes after which the run's config must not be written back (the tool says its
    /// own store failed, so what it left in the dir is not trustworthy).
    pub no_write_back_exit_codes: &'static [i32],
    /// Env the tool refuses to start without; `app configure` requires it in `env`.
    pub required_env: &'static [&'static str],
    /// Overrides the default exec run timeout (30 min); `exec --run-timeout` overrides both.
    pub run_timeout_secs: Option<u64>,
    /// Hosts the login browser may load during `app configure --login` (`*.name` = its
    /// subdomains). Empty: the app has no browser login in carry.
    pub login_domains: &'static [&'static str],
    /// Env set for the login command only (through `env`, so the login browser itself never
    /// sees it).
    pub login_env: &'static [(&'static str, &'static str)],
    pub configure: Configure,
}

const fn p(var: &'static str, rel: &'static str, is_dir: bool) -> EnvPath {
    EnvPath { var, rel, is_dir }
}

pub const APPS: &[App] = &[
    App {
        name: "gh",
        tool: "gh",
        paths: &[p("GH_CONFIG_DIR", "gh", true)],
        fixed_env: &[("GH_NO_UPDATE_NOTIFIER", "1"), ("GH_PROMPT_DISABLED", "1")],
        secret_env: &[],
        ignore: &["gh/state.yml"],
        login: Some(&[
            "auth",
            "login",
            "--web",
            "--hostname",
            "github.com",
            "--git-protocol",
            "https",
            // else the token goes to the system credential store (the macOS login
            // keychain), outside GH_CONFIG_DIR, and carry would never see it
            "--insecure-storage",
        ]),
        health: Some(Health {
            args: &["auth", "status"],
            expired_markers: &["is invalid", "bad credentials", "expired"],
        }),
        // A PAT cannot be revoked by the CLI; `gh auth logout` only forgets it locally.
        revoke: None,
        rotates: false,
        no_write_back_exit_codes: &[],
        required_env: &[],
        run_timeout_secs: None,
        login_domains: &[
            "github.com",
            "*.github.com",
            "*.githubassets.com",
            "*.githubusercontent.com",
        ],
        login_env: &[],
        configure: Configure::GhToken,
    },
    App {
        name: "aws",
        tool: "aws",
        paths: &[
            p("AWS_CONFIG_FILE", "aws/config", false),
            p("AWS_SHARED_CREDENTIALS_FILE", "aws/credentials", false),
        ],
        fixed_env: &[("AWS_PAGER", ""), ("AWS_CLI_AUTO_PROMPT", "off")],
        secret_env: &[],
        ignore: &["aws/cli/cache", "aws/sso/cache"],
        login: Some(&["sso", "login", "--no-browser"]),
        health: Some(Health {
            args: &["sts", "get-caller-identity"],
            expired_markers: &[
                "expiredtoken",
                "requestexpired",
                "invalidclienttokenid",
                "signaturedoesnotmatch",
            ],
        }),
        // Deleting a static access key needs iam:DeleteAccessKey on it; out of scope.
        revoke: None,
        rotates: false,
        no_write_back_exit_codes: &[],
        required_env: &[],
        run_timeout_secs: None,
        login_domains: &[
            "*.awsapps.com",
            "*.amazonaws.com",
            "*.signin.aws",
            "*.awsstatic.com",
        ],
        login_env: &[],
        configure: Configure::AwsKeys,
    },
    App {
        name: "az",
        tool: "az",
        paths: &[p("AZURE_CONFIG_DIR", "az", true)],
        fixed_env: &[
            ("AZURE_CORE_COLLECT_TELEMETRY", "no"),
            ("AZURE_CORE_NO_COLOR", "1"),
            ("AZURE_CORE_ONLY_SHOW_ERRORS", "1"),
            // keep the MSAL cache a file in AZURE_CONFIG_DIR (az's default off Windows);
            // encrypted, it would live in the Keychain / libsecret, outside the carried dir
            ("AZURE_CORE_ENCRYPT_TOKEN_CACHE", "false"),
        ],
        secret_env: &[],
        ignore: &[
            "az/commands",
            "az/telemetry",
            "az/logs",
            // seen written by az 2.87.0 on runs that change no credential
            "az/versionCheck.json",
            "az/commandIndex.json",
            "az/helpIndex.json",
            "az/extensionIndex.json",
            "az/extensionHelpIndex.json",
            "az/az.sess",
            "az/az.json",
        ],
        login: Some(&["login", "--use-device-code"]),
        health: Some(Health {
            args: &["account", "get-access-token", "--output", "none"],
            expired_markers: &["aadsts700082", "aadsts50173", "invalid_grant", "expired"],
        }),
        revoke: None,
        // Entra ID issues a new refresh token on every refresh.
        rotates: true,
        no_write_back_exit_codes: &[],
        required_env: &[],
        run_timeout_secs: None,
        login_domains: &[
            "microsoft.com",
            "*.microsoft.com",
            "*.microsoftonline.com",
            "login.live.com",
            "*.msauth.net",
            "*.msftauth.net",
        ],
        login_env: &[],
        configure: Configure::Files,
    },
    App {
        name: "gcloud",
        tool: "gcloud",
        paths: &[p("CLOUDSDK_CONFIG", "gcloud", true)],
        fixed_env: &[
            ("CLOUDSDK_CORE_DISABLE_PROMPTS", "1"),
            ("CLOUDSDK_COMPONENT_MANAGER_DISABLE_UPDATE_CHECK", "1"),
        ],
        secret_env: &[],
        ignore: &[
            "gcloud/logs",
            "gcloud/.last_survey_prompt.yaml",
            "gcloud/.last_update_check.json",
            "gcloud/.last_opt_in_prompt.yaml",
            "gcloud/gce",
            "gcloud/config_sentinel",
        ],
        login: Some(&["auth", "login"]),
        health: Some(Health {
            args: &["auth", "print-access-token"],
            expired_markers: &["invalid_grant", "expired", "reauthentication"],
        }),
        revoke: Some(&["auth", "revoke", "--all"]),
        rotates: false,
        no_write_back_exit_codes: &[],
        required_env: &[],
        run_timeout_secs: None,
        // Plain `gcloud auth login` signs in with a localhost redirect (no code to paste) when it
        // thinks it can open a browser. On Linux that needs DISPLAY, WAYLAND_DISPLAY or
        // MIR_SOCKET to be set; otherwise it silently switches to the paste-the-code flow.
        // MIR_SOCKET is read by nothing else, so it is the one set, for the login command only.
        // www.google.com: some Google sign-ins load reCAPTCHA from it.
        login_domains: &[
            "accounts.google.com",
            "www.google.com",
            "*.gstatic.com",
            "*.googleusercontent.com",
        ],
        login_env: &[("MIR_SOCKET", "carry-login")],
        configure: Configure::Files,
    },
    App {
        name: "kubectl",
        tool: "kubectl",
        paths: &[p("KUBECONFIG", "kube/config", false)],
        fixed_env: &[],
        secret_env: &[],
        ignore: &[],
        login: None,
        health: Some(Health {
            args: &["auth", "whoami"],
            expired_markers: &["unauthorized", "expired", "invalid_grant"],
        }),
        revoke: None,
        // The OIDC auth provider writes rotated refresh tokens back into the kubeconfig.
        rotates: true,
        no_write_back_exit_codes: &[],
        required_env: &[],
        run_timeout_secs: None,
        login_domains: &[],
        login_env: &[],
        configure: Configure::RawFile("kube/config"),
    },
    App {
        name: "apl",
        tool: "apl",
        paths: &[
            p("XDG_CONFIG_HOME", "xdg/config", true),
            p("XDG_DATA_HOME", "xdg/data", true),
        ],
        // apl's stateless mode: no keyring, absolute XDG dirs, APL_MASTER_KEY the only key.
        fixed_env: &[("APL_STATELESS", "1")],
        secret_env: &["APL_MASTER_KEY"],
        ignore: &[],
        login: Some(&["login", "{account}"]),
        health: Some(Health {
            args: &["doctor"],
            expired_markers: &["expired", "invalid_grant", "revoked"],
        }),
        revoke: Some(&["logout", "{account}", "--yes"]),
        rotates: true,
        // 4: apl's own store failed (a refreshed token may be half-saved): never written back
        no_write_back_exit_codes: &[7],
        required_env: &["APL_MASTER_KEY"],
        run_timeout_secs: None,
        login_domains: &[
            "accounts.google.com",
            "www.google.com",
            "login.microsoftonline.com",
        ],
        login_env: &[],
        configure: Configure::Files,
    },
];

pub fn get(name: &str) -> Option<&'static App> {
    APPS.iter().find(|a| a.name == name)
}

pub fn names() -> Vec<&'static str> {
    APPS.iter().map(|a| a.name).collect()
}

/// Substitute `{account}` in catalog args.
pub fn render(args: &[&str], account: &str) -> Vec<String> {
    args.iter()
        .map(|a| a.replace("{account}", account))
        .collect()
}

impl App {
    /// Is `rel` (relative to the config root) one of this app's config paths?
    pub fn owns(&self, rel: &str) -> bool {
        self.paths.iter().any(|p| {
            if p.is_dir {
                rel.strip_prefix(p.rel)
                    .is_some_and(|r| r.starts_with('/') && r.len() > 1)
            } else {
                rel == p.rel
            }
        })
    }
    /// Is `rel` excluded from write-back (log, cache, update check)?
    pub fn ignored(&self, rel: &str) -> bool {
        self.ignore
            .iter()
            .any(|i| rel == *i || rel.strip_prefix(i).is_some_and(|r| r.starts_with('/')))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn catalog_is_consistent() {
        let mut seen = std::collections::BTreeSet::new();
        for a in APPS {
            assert!(seen.insert(a.name), "duplicate app {}", a.name);
            assert!(!a.paths.is_empty(), "{} has no config path", a.name);
            for p in a.paths {
                assert!(!p.rel.starts_with('/') && !p.rel.contains(".."));
            }
            if let Configure::RawFile(f) = a.configure {
                assert!(a.owns(f), "{}: raw file {f} is not a config path", a.name);
            }
        }
        assert_eq!(names(), vec!["gh", "aws", "az", "gcloud", "kubectl", "apl"]);
    }

    #[test]
    fn login_entries() {
        for a in APPS {
            if !a.login_domains.is_empty() {
                assert!(
                    a.login.is_some(),
                    "{}: login domains without a login",
                    a.name
                );
            }
            for d in a.login_domains {
                let host = d.strip_prefix("*.").unwrap_or(d);
                assert!(
                    !host.contains('*') && !host.contains('/') && host.contains('.'),
                    "{d}"
                );
            }
        }
        let g = get("gcloud").unwrap();
        assert_eq!(
            g.login,
            Some(&["auth", "login"][..]),
            "the paste-the-code flow is not driven"
        );
        assert_eq!(g.login_env, &[("MIR_SOCKET", "carry-login")]);
        let apl = get("apl").unwrap();
        assert_eq!(
            apl.login_domains,
            &[
                "accounts.google.com",
                "www.google.com",
                "login.microsoftonline.com"
            ]
        );
        assert!(get("kubectl").unwrap().login_domains.is_empty());
    }

    #[test]
    fn owns_and_ignores() {
        let gh = get("gh").unwrap();
        assert!(gh.owns("gh/hosts.yml"));
        assert!(!gh.owns("gh"));
        assert!(!gh.owns("ghx/hosts.yml"));
        assert!(gh.ignored("gh/state.yml"));
        let aws = get("aws").unwrap();
        assert!(aws.owns("aws/credentials") && !aws.owns("aws/credentials2"));
        let gc = get("gcloud").unwrap();
        assert!(gc.ignored("gcloud/logs/2026.12.11/x.log"));
        assert!(!gc.ignored("gcloud/logsx"));
        assert_eq!(
            render(&["logout", "{account}", "--yes"], "work"),
            vec!["logout", "work", "--yes"]
        );
    }
}
