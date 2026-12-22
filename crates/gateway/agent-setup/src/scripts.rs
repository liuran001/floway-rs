//! The bodies of the setup scripts, the same for everyone. Port of
//! `gateway/agent-setup/runtime/scripts/generate-assets.ts` and
//! `src/script-assets.ts`.
//!
//! The sources are grouped by what they are for. A script needs its functions
//! in another order, so it is put together from sections of them.

use std::sync::LazyLock;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScriptAgent {
    Claude,
    Codex,
    Omp,
    Pi,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScriptLanguage {
    Sh,
    Ps1,
}

macro_rules! installer {
    ($file:literal) => {
        include_str!(concat!(
            "../../../../floway/gateway/agent-setup/runtime/installers/",
            $file
        ))
    };
}

pub const OMP_EXTENSION: &str = installer!("node/omp-extension.js");
pub const PI_EXTENSION: &str = installer!("node/pi-extension.js");

const JSONC_EDIT: &str = installer!("node/jsonc-edit.mjs");
const PI_INSTALLATION: &str = installer!("node/pi-installation.mjs");

mod bash {
    pub const OUTPUT: &str = installer!("bash/common/output.sh");
    pub const MAIN: &str = installer!("bash/common/main.sh");
    pub const PROCESS: &str = installer!("bash/common/process.sh");
    pub const JQ: &str = installer!("bash/common/jq.sh");
    pub const CLI: &str = installer!("bash/common/cli.sh");
    pub const MANAGED_FILE: &str = installer!("bash/common/managed-file.sh");
    pub const CLAUDE: &str = installer!("bash/claude.sh");
    pub const CODEX: &str = installer!("bash/codex.sh");
    pub const OMP: &str = installer!("bash/omp.sh");
    pub const PI: &str = installer!("bash/pi.sh");
}

mod powershell {
    pub const OUTPUT: &str = installer!("powershell/common/output.ps1");
    pub const PLATFORM: &str = installer!("powershell/common/platform.ps1");
    pub const JSON_DOCUMENT: &str = installer!("powershell/common/json-document.ps1");
    pub const MAIN: &str = installer!("powershell/common/main.ps1");
    pub const MANAGED_FILE: &str = installer!("powershell/common/managed-file.ps1");
    pub const PROCESS: &str = installer!("powershell/common/process.ps1");
    pub const CLI: &str = installer!("powershell/common/cli.ps1");
    pub const CLAUDE: &str = installer!("powershell/claude.ps1");
    pub const CODEX: &str = installer!("powershell/codex.ps1");
    pub const OMP: &str = installer!("powershell/omp.ps1");
    pub const PI: &str = installer!("powershell/pi.ps1");
}

/// Cuts a source at the places where these texts begin.
fn cut<const N: usize>(mut source: &'static str, boundaries: [&str; N]) -> ([&'static str; N], &'static str) {
    let before = boundaries.map(|boundary| {
        let at = source.find(boundary);
        let (before, after) = source.split_at(at.unwrap_or_else(|| panic!("a source lacks {boundary:?}")));
        source = after;
        before
    });
    (before, source)
}

fn bash_common() -> String {
    let ([main], run) = cut(bash::MAIN, ["# --- run"]);
    let ([cli], install) = cut(bash::CLI, ["_install_brew_cask() {"]);
    [
        bash::OUTPUT,
        "\n",
        main,
        bash::PROCESS,
        "\n",
        bash::JQ,
        "\n",
        cli,
        bash::MANAGED_FILE,
        "\n",
        install,
        run,
    ]
    .concat()
}

fn powershell_common() -> String {
    let ([platform], get_platform) = cut(powershell::PLATFORM, ["function Get-SetupPlatform"]);
    let ([main], run) = cut(powershell::MAIN, ["# --- run"]);
    let ([managed_file], rollback) = cut(powershell::MANAGED_FILE, ["# Rollback retains"]);
    let ([process, inherit], captured) = cut(
        powershell::PROCESS,
        ["# Inherit stdout/stderr", "# Captured commands are noninteractive"],
    );
    [
        powershell::OUTPUT,
        platform,
        powershell::JSON_DOCUMENT,
        "\n",
        main,
        managed_file,
        process,
        get_platform,
        "\n",
        inherit,
        powershell::CLI,
        "\n",
        rollback,
        "\n",
        captured,
        run,
    ]
    .concat()
}

/// A function that writes a script for Node into the working directory.
fn bash_node_helper(name: &str, file: &str, source: &str) -> String {
    format!("\n{name}() {{\n  cat <<'EOF' > \"$SETUP_TMPDIR/{file}\"\n{source}\nEOF\n}}\n")
}

fn powershell_node_helper(name: &str, file: &str, source: &str) -> String {
    format!(
        "
function {name} {{
  $target = Join-Path $script:PiTmpDir '{file}'
  $content = @'
{source}
'@
  [System.IO.File]::WriteAllText($target, $content, (New-Object Text.UTF8Encoding($false)))
}}
"
    )
}

fn bash_pi_helpers() -> String {
    bash_node_helper("_write_jsonc_editor", "jsonc-edit.mjs", JSONC_EDIT)
        + &bash_node_helper("_write_pi_installation_checker", "pi-installation.mjs", PI_INSTALLATION)
}

fn powershell_pi_helpers() -> String {
    powershell_node_helper("Write-SetupJsoncEditor", "jsonc-edit.mjs", JSONC_EDIT)
        + &powershell_node_helper(
            "Write-SetupPiInstallationChecker",
            "pi-installation.mjs",
            PI_INSTALLATION,
        )
}

/// `SETUP_SCRIPT_BODIES`, in parts.
pub fn setup_script_body(agent: ScriptAgent, language: ScriptLanguage) -> [&'static str; 3] {
    static BASH: LazyLock<String> = LazyLock::new(bash_common);
    static BASH_PI: LazyLock<String> = LazyLock::new(bash_pi_helpers);
    static POWERSHELL: LazyLock<String> = LazyLock::new(powershell_common);
    static POWERSHELL_PI: LazyLock<String> = LazyLock::new(powershell_pi_helpers);
    match (language, agent) {
        (ScriptLanguage::Sh, ScriptAgent::Claude) => [&BASH, "", bash::CLAUDE],
        (ScriptLanguage::Sh, ScriptAgent::Codex) => [&BASH, "", bash::CODEX],
        (ScriptLanguage::Sh, ScriptAgent::Omp) => [&BASH, "", bash::OMP],
        (ScriptLanguage::Sh, ScriptAgent::Pi) => [&BASH, &BASH_PI, bash::PI],
        (ScriptLanguage::Ps1, ScriptAgent::Claude) => [&POWERSHELL, "", powershell::CLAUDE],
        (ScriptLanguage::Ps1, ScriptAgent::Codex) => [&POWERSHELL, "", powershell::CODEX],
        (ScriptLanguage::Ps1, ScriptAgent::Omp) => [&POWERSHELL, "", powershell::OMP],
        (ScriptLanguage::Ps1, ScriptAgent::Pi) => [&POWERSHELL, &POWERSHELL_PI, powershell::PI],
    }
}
