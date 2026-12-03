use anyhow::Result;
use clap::CommandFactory;
use clap_complete::{Shell, generate};

use crate::Cli;

pub fn run(shell: Shell) -> Result<()> {
    let mut cmd = Cli::command();
    let name = cmd.get_name().to_string();

    if shell == Shell::Zsh {
        let mut buf = Vec::new();
        generate(shell, &mut cmd, &name, &mut buf);
        let mut script = String::from_utf8(buf)?;

        // Remove #compdef — not needed when sourcing directly
        script = script.replace("#compdef codexctl\n", "");

        // Complete both local profiles and cached server account aliases.
        let profile_fn = r#"
_codexctl_profiles() {
    local -a profiles
    local profiles_dir="$HOME/.codexctl/profiles"
    if [[ -d "$profiles_dir" ]]; then
        profiles+=("${(@f)$(ls "$profiles_dir" 2>/dev/null)}")
    fi
    local central_dir="$HOME/.codexctl/central"
    if [[ -d "$central_dir" ]]; then
        local f
        for f in "$central_dir"/*.json(N); do
            local base="${f:t:r}"
            [[ "$base" == .* ]] && continue
            profiles+=("$base")
        done
    fi
    profiles=(${(u)profiles})
    (( ${#profiles} )) && compadd -a profiles
}
"#;

        // Replace _default with _codexctl_profiles for alias and --account arguments
        script = script.replace(
            "':alias -- Profile alias to switch to:_default'",
            "':alias -- Profile alias to switch to:_codexctl_profiles'",
        );
        script = script.replace(
            "'::alias -- Profile alias to switch to (auto-selects most available if omitted):_default'",
            "'::alias -- Profile alias to switch to (auto-selects most available if omitted):_codexctl_profiles'",
        );
        script = script.replace(
            "':alias -- Profile alias to remove:_default'",
            "':alias -- Profile alias to remove:_codexctl_profiles'",
        );
        script = script.replace(
            "'::alias -- Profile alias to redeem for (defaults to the active account):_default'",
            "'::alias -- Profile alias to redeem for (defaults to the active account):_codexctl_profiles'",
        );
        script = script.replace(
            "'--account=[Profile alias the command runs as]:ACCOUNT:_default'",
            "'--account=[Profile alias the command runs as]:ACCOUNT:_codexctl_profiles'",
        );
        script = script.replace(
            "'--account=[Pin this launch to one server account without switching other sessions]:ACCOUNT:_default'",
            "'--account=[Pin this launch to one server account without switching other sessions]:ACCOUNT:_codexctl_profiles'",
        );

        // Insert profile function before the main _codexctl function
        print!("{profile_fn}{script}");
        println!("compdef _codexctl codexctl");
    } else if shell == Shell::Bash {
        generate(shell, &mut cmd, name, &mut std::io::stdout());
        println!();
        println!(r#"_codexctl_profiles() {{"#);
        println!(r#"  local names=""#);
        println!(r#"  if [[ -d "$HOME/.codexctl/profiles" ]]; then"#);
        println!(r#"    names="$(ls "$HOME/.codexctl/profiles" 2>/dev/null)""#);
        println!(r#"  fi"#);
        println!(r#"  if [[ -d "$HOME/.codexctl/central" ]]; then"#);
        println!(r#"    local f base"#);
        println!(r#"    for f in "$HOME/.codexctl/central"/*.json; do"#);
        println!(r#"      [[ -f "$f" ]] || continue"#);
        println!(r#"      base="$(basename "$f" .json)""#);
        println!(r#"      [[ "$base" == .* ]] && continue"#);
        println!(r#"      names="$names $base""#);
        println!(r#"    done"#);
        println!(r#"  fi"#);
        println!(r#"  COMPREPLY=($(compgen -W "$names" -- "${{COMP_WORDS[COMP_CWORD]}}"))"#);
        println!(r#"}}"#);
        println!(r#"complete -F _codexctl_profiles codexctl use"#);
        println!(r#"complete -F _codexctl_profiles codexctl remove"#);
        println!(r#"complete -F _codexctl_profiles codexctl reset"#);
        // `exec` is left out on purpose: these rules bind by command name, so
        // adding it would take over completion for the shell's own `exec`.
    } else if shell == Shell::Fish {
        generate(shell, &mut cmd, name, &mut std::io::stdout());
        println!();
        println!(
            r#"function __codexctl_aliases; ls ~/.codexctl/profiles/ 2>/dev/null; for f in ~/.codexctl/central/*.json; test -f "$f"; and basename "$f" .json | string match -rv '^\.'; end; end"#
        );
        println!(
            r#"complete -c codexctl -n '__fish_seen_subcommand_from use remove reset' -xa '(__codexctl_aliases)'"#
        );
        println!(
            r#"complete -c codexctl -n '__fish_seen_subcommand_from codex exec' -l account -xa '(__codexctl_aliases)'"#
        );
    } else {
        generate(shell, &mut cmd, name, &mut std::io::stdout());
    }

    Ok(())
}
