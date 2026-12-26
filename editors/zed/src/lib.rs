use std::fs;
use zed_extension_api::{
    self as zed,
    lsp::{Completion, CompletionKind, Symbol, SymbolKind},
    serde_json,
    settings::LspSettings,
    CodeLabel, CodeLabelSpan, LanguageServerId, Result,
};

const GITHUB_REPO: &str = "conikeec/blood-lsp";
const SERVER_ID: &str = "blood-lsp";

struct ServerCommand {
    command: String,
    args: Vec<String>,
    env: Vec<(String, String)>,
}

struct BloodExtension {
    cached_binary_path: Option<String>,
}

impl BloodExtension {
    fn resolve_server_binary(
        &mut self,
        language_server_id: &LanguageServerId,
        worktree: &zed::Worktree,
    ) -> Result<ServerCommand> {
        let lsp_settings = LspSettings::for_worktree(SERVER_ID, worktree).ok();
        let env = lsp_settings
            .as_ref()
            .and_then(|s| s.binary.as_ref())
            .and_then(|b| b.env.clone())
            .map(|m| m.into_iter().collect::<Vec<_>>())
            .unwrap_or_default();

        // 1. Respect explicit user-configured binary path in Zed settings.json
        if let Some(binary) = lsp_settings.as_ref().and_then(|s| s.binary.as_ref()) {
            if let Some(path) = &binary.path {
                let args = binary.arguments.clone().unwrap_or_default();
                return Ok(ServerCommand {
                    command: path.clone(),
                    args,
                    env,
                });
            }
        }

        let extra_args = lsp_settings
            .as_ref()
            .and_then(|s| s.binary.as_ref())
            .and_then(|b| b.arguments.clone())
            .unwrap_or_default();

        let blood_on_path = worktree.which("blood");

        // 2. Prefer `blood-lsp` on PATH (hybrid mode with compiler-backed `blood lsp`)
        if let Some(path) = worktree.which("blood-lsp") {
            let mut args = Vec::new();
            if let Some(blood_bin) = blood_on_path {
                args.push("--blood-bin".to_string());
                args.push(blood_bin);
            }
            args.extend(extra_args);
            return Ok(ServerCommand {
                command: path,
                args,
                env,
            });
        }

        // 3. Cached downloaded release binary from previous Zed session
        if let Some(path) = &self.cached_binary_path {
            if fs::metadata(path).is_ok_and(|m| m.is_file()) {
                let mut args = Vec::new();
                if let Some(blood_bin) = blood_on_path {
                    args.push("--blood-bin".to_string());
                    args.push(blood_bin);
                }
                args.extend(extra_args);
                return Ok(ServerCommand {
                    command: path.clone(),
                    args,
                    env,
                });
            }
        }

        // 4. Try downloading prebuilt `blood-lsp` binary from GitHub Releases
        if let Ok(downloaded) = self.download_release_binary(language_server_id) {
            self.cached_binary_path = Some(downloaded.clone());
            let mut args = Vec::new();
            if let Some(blood_bin) = blood_on_path {
                args.push("--blood-bin".to_string());
                args.push(blood_bin);
            }
            args.extend(extra_args);
            return Ok(ServerCommand {
                command: downloaded,
                args,
                env,
            });
        }

        // 5. Seamless fallback to native `blood lsp` if the Blood compiler is installed
        if let Some(blood_bin) = blood_on_path {
            let mut args = vec!["lsp".to_string()];
            args.extend(extra_args);
            return Ok(ServerCommand {
                command: blood_bin,
                args,
                env,
            });
        }

        Err(
            "Neither `blood-lsp` nor `blood` was found on PATH. Install Blood (`https://blood-lang.org`) \
             or install `blood-lsp` (`cargo install --git https://github.com/conikeec/blood-lsp blood-lsp`)."
                .to_string(),
        )
    }

    fn download_release_binary(&self, language_server_id: &LanguageServerId) -> Result<String> {
        zed::set_language_server_installation_status(
            language_server_id,
            &zed::LanguageServerInstallationStatus::CheckingForUpdate,
        );

        let release = zed::latest_github_release(
            GITHUB_REPO,
            zed::GithubReleaseOptions {
                require_assets: true,
                pre_release: false,
            },
        )?;

        let (platform, arch) = zed::current_platform();
        let target = match (platform, arch) {
            (zed::Os::Mac, zed::Architecture::Aarch64) => "aarch64-apple-darwin",
            (zed::Os::Mac, zed::Architecture::X8664) => "x86_64-apple-darwin",
            (zed::Os::Linux, zed::Architecture::X8664) => "x86_64-unknown-linux-gnu",
            (zed::Os::Linux, zed::Architecture::Aarch64) => "aarch64-unknown-linux-gnu",
            (zed::Os::Windows, zed::Architecture::X8664) => "x86_64-pc-windows-msvc",
            _ => return Err(format!("unsupported platform: {platform:?} {arch:?}")),
        };

        let is_windows = matches!(platform, zed::Os::Windows);
        let asset_ext = if is_windows { "zip" } else { "tar.gz" };
        let asset_name = format!("blood-lsp-{target}.{asset_ext}");

        let asset = release
            .assets
            .iter()
            .find(|a| a.name == asset_name)
            .ok_or_else(|| format!("release asset `{asset_name}` not found"))?;

        let version_dir = format!("blood-lsp-{}", release.version);
        let bin_name = if is_windows {
            "blood-lsp.exe"
        } else {
            "blood-lsp"
        };
        let binary_path = format!("{version_dir}/{bin_name}");

        if !fs::metadata(&binary_path).is_ok_and(|m| m.is_file()) {
            zed::set_language_server_installation_status(
                language_server_id,
                &zed::LanguageServerInstallationStatus::Downloading,
            );

            let file_type = if is_windows {
                zed::DownloadedFileType::Zip
            } else {
                zed::DownloadedFileType::GzipTar
            };

            zed::download_file(&asset.download_url, &version_dir, file_type)
                .map_err(|e| format!("failed to download `{asset_name}`: {e}"))?;

            zed::make_file_executable(&binary_path)?;

            // Clean up older cached versions
            if let Ok(entries) = fs::read_dir(".") {
                for entry in entries.flatten() {
                    let name = entry.file_name();
                    let name_str = name.to_string_lossy();
                    let is_cached_version =
                        name_str.strip_prefix("blood-lsp-").is_some_and(|version| {
                            version
                                .chars()
                                .next()
                                .is_some_and(|c| c.is_ascii_digit() || c == 'v')
                                && entry.path().join(bin_name).is_file()
                        });
                    if is_cached_version && name_str != version_dir {
                        let _ = fs::remove_dir_all(entry.path());
                    }
                }
            }
        }

        zed::set_language_server_installation_status(
            language_server_id,
            &zed::LanguageServerInstallationStatus::None,
        );

        Ok(binary_path)
    }
}

impl zed::Extension for BloodExtension {
    fn new() -> Self {
        Self {
            cached_binary_path: None,
        }
    }

    fn language_server_command(
        &mut self,
        language_server_id: &LanguageServerId,
        worktree: &zed::Worktree,
    ) -> Result<zed::Command> {
        let cmd = self.resolve_server_binary(language_server_id, worktree)?;
        Ok(zed::Command {
            command: cmd.command,
            args: cmd.args,
            env: cmd.env,
        })
    }

    fn language_server_initialization_options(
        &mut self,
        _language_server_id: &LanguageServerId,
        worktree: &zed::Worktree,
    ) -> Result<Option<serde_json::Value>> {
        let settings = LspSettings::for_worktree(SERVER_ID, worktree)
            .ok()
            .and_then(|s| s.initialization_options);
        Ok(settings)
    }

    fn language_server_workspace_configuration(
        &mut self,
        _language_server_id: &LanguageServerId,
        worktree: &zed::Worktree,
    ) -> Result<Option<serde_json::Value>> {
        let settings = LspSettings::for_worktree(SERVER_ID, worktree)
            .ok()
            .and_then(|s| s.settings);
        Ok(settings)
    }

    fn label_for_completion(
        &self,
        _language_server_id: &LanguageServerId,
        completion: Completion,
    ) -> Option<CodeLabel> {
        let detail = completion.detail.as_deref();
        match completion.kind? {
            CompletionKind::Function | CompletionKind::Method => {
                let (code, filter_range) = function_completion_code(&completion.label, detail);
                Some(CodeLabel {
                    spans: vec![CodeLabelSpan::code_range(0..code.len())],
                    filter_range: filter_range.into(),
                    code,
                })
            }
            CompletionKind::Struct | CompletionKind::Enum | CompletionKind::Interface => {
                let kw = match completion.kind? {
                    CompletionKind::Struct => "struct",
                    CompletionKind::Enum => "enum",
                    _ => "trait",
                };
                let code = format!("{kw} {}", completion.label);
                let start = kw.len() + 1;
                Some(CodeLabel {
                    spans: vec![CodeLabelSpan::code_range(0..code.len())],
                    filter_range: (start..code.len()).into(),
                    code,
                })
            }
            CompletionKind::Field => {
                let (code, filter_range) = field_completion_code(&completion.label, detail);
                Some(CodeLabel {
                    spans: vec![CodeLabelSpan::code_range(0..code.len())],
                    filter_range: filter_range.into(),
                    code,
                })
            }
            _ => None,
        }
    }

    fn label_for_symbol(
        &self,
        _language_server_id: &LanguageServerId,
        symbol: Symbol,
    ) -> Option<CodeLabel> {
        let prefix = match symbol.kind {
            SymbolKind::Function | SymbolKind::Method => "fn ",
            SymbolKind::Struct => "struct ",
            SymbolKind::Enum => "enum ",
            SymbolKind::Interface => "trait ",
            SymbolKind::Constant => "const ",
            SymbolKind::Module => "namespace ",
            _ => return None,
        };
        let code = format!("{prefix}{}", symbol.name);
        Some(CodeLabel {
            spans: vec![CodeLabelSpan::code_range(0..code.len())],
            filter_range: (prefix.len()..code.len()).into(),
            code,
        })
    }
}

fn function_completion_code(label: &str, detail: Option<&str>) -> (String, std::ops::Range<usize>) {
    let Some(detail) = detail.map(str::trim).filter(|d| !d.is_empty()) else {
        let code = format!("fn {label}()");
        return (code, 3..3 + label.len());
    };

    if let Some(start) = declaration_label_start(detail, label) {
        return (detail.to_string(), start..start + label.len());
    }

    // The hybrid server describes stdlib and builtin methods with an anonymous
    // signature such as `fn(path: str) -> str`. Insert the completion label;
    // using the detail verbatim makes the function name disappear in Zed.
    if let Some(rest) = detail.strip_prefix("fn") {
        if rest.starts_with('(') || rest.starts_with('<') {
            let code = format!("fn {label}{rest}");
            return (code, 3..3 + label.len());
        }
        if let Some(rest) = rest.strip_prefix(' ') {
            // Workspace declarations already contain the name, possibly as
            // `Type.method`. Keep those, but locate the exact final segment
            // rather than an earlier substring (for example `x` in `Box.x`).
            if let Some(start) = declaration_label_start(detail, label) {
                return (detail.to_string(), start..start + label.len());
            }
            if rest.starts_with('(') || rest.starts_with('<') {
                let code = format!("fn {label}{rest}");
                return (code, 3..3 + label.len());
            }
        }
    }

    if detail.starts_with('(') || detail.starts_with('<') {
        let code = format!("fn {label}{detail}");
        return (code, 3..3 + label.len());
    }

    // A prose detail is documentation, not a signature. Do not splice it into
    // the code label where Zed will try to highlight it as Blood.
    let code = format!("fn {label}()");
    (code, 3..3 + label.len())
}

fn declaration_label_start(detail: &str, label: &str) -> Option<usize> {
    let declaration = detail
        .strip_prefix("pub ")
        .or_else(|| detail.strip_prefix("priv "))
        .unwrap_or(detail);
    let declaration_offset = detail.len() - declaration.len();
    let after_fn = declaration.strip_prefix("fn ")?;
    let name_end = after_fn
        .find(|c: char| c == '(' || c == '<' || c.is_whitespace())
        .unwrap_or(after_fn.len());
    let qualified_name = &after_fn[..name_end];
    let label_start = qualified_name.rfind(label)?;
    if label_start + label.len() != qualified_name.len() {
        return None;
    }
    if label_start > 0 && !qualified_name[..label_start].ends_with('.') {
        return None;
    }
    Some(declaration_offset + 3 + label_start)
}

fn field_completion_code(label: &str, detail: Option<&str>) -> (String, std::ops::Range<usize>) {
    let Some(detail) = detail.map(str::trim).filter(|d| !d.is_empty()) else {
        return (label.to_string(), 0..label.len());
    };

    if let Some(rest) = detail.strip_prefix(label) {
        if rest.trim_start().starts_with(':') {
            return (detail.to_string(), 0..label.len());
        }
    }

    // Some servers send only the field type as `detail`.
    let code = format!("{label}: {detail}");
    (code, 0..label.len())
}

zed::register_extension!(BloodExtension);

#[cfg(test)]
mod tests {
    use super::{field_completion_code, function_completion_code};

    #[test]
    fn anonymous_stdlib_signature_gets_function_name() {
        let (code, range) = function_completion_code(
            "read_text",
            Some("fn(path: str) -> str fails { std.sys.IoError, Malformed }"),
        );
        assert_eq!(
            code,
            "fn read_text(path: str) -> str fails { std.sys.IoError, Malformed }"
        );
        assert_eq!(&code[range], "read_text");
    }

    #[test]
    fn generic_anonymous_signature_gets_name_before_type_params() {
        let (code, range) = function_completion_code("show", Some("fn<T: Show>(v: T) -> str"));
        assert_eq!(code, "fn show<T: Show>(v: T) -> str");
        assert_eq!(&code[range], "show");
    }

    #[test]
    fn workspace_declaration_is_not_duplicated() {
        let detail = "pub fn Point.len_sq(p: Point) -> i64";
        let (code, range) = function_completion_code("len_sq", Some(detail));
        assert_eq!(code, detail);
        assert_eq!(&code[range], "len_sq");
    }

    #[test]
    fn filter_range_uses_final_name_segment() {
        let detail = "pub fn Box.x(b: Box) -> i64";
        let (code, range) = function_completion_code("x", Some(detail));
        assert_eq!(code, detail);
        assert_eq!(range, 11..12);
    }

    #[test]
    fn prose_detail_does_not_replace_name() {
        let (code, range) = function_completion_code("dbg", Some("Debug-print value in tests"));
        assert_eq!(code, "fn dbg()");
        assert_eq!(&code[range], "dbg");
    }

    #[test]
    fn field_type_detail_gets_field_name() {
        let (code, range) = field_completion_code("x", Some("i64"));
        assert_eq!(code, "x: i64");
        assert_eq!(&code[range], "x");

        let (code, range) = field_completion_code("x", Some("x: i64"));
        assert_eq!(code, "x: i64");
        assert_eq!(&code[range], "x");
    }
}
