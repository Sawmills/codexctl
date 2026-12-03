use anyhow::Result;
use clap::CommandFactory;
use clap_complete::{Shell, generate};

use crate::Cli;

pub fn print_aliases() {
    let mut aliases = Vec::new();
    if let Ok(paths) = crate::config::default_paths()
        && let Ok(entries) = std::fs::read_dir(paths.profiles_dir())
    {
        for entry in entries.flatten() {
            if let Some(name) = entry.file_name().to_str()
                && !name.starts_with('.')
            {
                aliases.push(name.to_owned());
            }
        }
    }
    #[cfg(feature = "central-prototype")]
    aliases.extend(codexctl::central::remote::cached_aliases());
    aliases.sort();
    aliases.dedup();
    for alias in aliases {
        println!("{alias}");
    }
}

pub fn run(shell: Shell) -> Result<()> {
    let mut cmd = Cli::command();
    let name = cmd.get_name().to_string();

    if shell == Shell::Zsh {
        let mut buf = Vec::new();
        generate(shell, &mut cmd, &name, &mut buf);
        let mut script = String::from_utf8(buf)?;

        // Remove #compdef — not needed when sourcing directly
        script = script.replace("#compdef codexctl\n", "");

        // Complete both local profiles and cached server account aliases offline.
        let profile_fn = r#"
_codexctl_profiles() {
    local -a profiles
    profiles=("${(@f)$(codexctl complete-aliases 2>/dev/null)}")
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
            "'--account=[Pin this launch to one server account without switching other sessions.]:ACCOUNT:_default'",
            "'--account=[Pin this launch to one server account without switching other sessions.]:ACCOUNT:_codexctl_profiles'",
        );
        script = script.replace(
            "'--account=[Pin this launch to one server account without switching other sessions]:ACCOUNT:_default'",
            "'--account=[Pin this launch to one server account without switching other sessions]:ACCOUNT:_codexctl_profiles'",
        );

        // Insert profile function before the main _codexctl function
        print!("{profile_fn}{script}");
        println!("compdef _codexctl codexctl");
    } else if shell == Shell::Bash {
        let mut buf = Vec::new();
        generate(shell, &mut cmd, &name, &mut buf);
        let script = String::from_utf8(buf)?;
        print!("{script}");
        println!();
        println!(r#"_codexctl_profiles() {{"#);
        println!(r#"  local cur="${{COMP_WORDS[COMP_CWORD]}}" alias"#);
        println!(r#"  COMPREPLY=()"#);
        println!(r#"  while IFS= read -r alias; do"#);
        println!(r#"    [[ "$alias" == "$cur"* ]] && COMPREPLY+=("$alias")"#);
        println!(r#"  done < <(codexctl complete-aliases 2>/dev/null)"#);
        println!(r#"}}"#);
    } else if shell == Shell::Fish {
        generate(shell, &mut cmd, name, &mut std::io::stdout());
        println!();
        println!(
            r#"complete -c codexctl -n '__fish_seen_subcommand_from use remove reset' -xa '(codexctl complete-aliases 2>/dev/null)'"#
        );
        println!(
            r#"complete -c codexctl -n '__fish_seen_subcommand_from codex exec' -l account -xa '(codexctl complete-aliases 2>/dev/null)'"#
        );
    } else {
        generate(shell, &mut cmd, name, &mut std::io::stdout());
    }

    Ok(())
}
