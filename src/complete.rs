//! Completion scripts for shells, the words those scripts ask peermux
//! for, and the manual page.

use clap::ValueEnum;
use std::io::Write;

#[derive(Clone, Copy, ValueEnum)]
pub enum Shell {
    Bash,
    Zsh,
    Fish,
}

/// What a script asks for while something is being typed.
#[derive(Clone, Copy, ValueEnum)]
pub enum Words {
    /// The sessions of the running server.
    Sessions,
    /// What can be opened: hosts of the SSH configuration, and aliases.
    Targets,
}

/// After what clap makes, for each shell: session names after `attach -t`
/// and targets as the first word after `open` and `run`, asked of peermux
/// itself (of the server `-L` names). What it answers is never given to
/// the shell to read as anything but words.
const BASH: &str = r#"
_peermux_words() {
    local cur=${COMP_WORDS[COMP_CWORD]} prev=${COMP_WORDS[COMP_CWORD-1]} sub= kind= given=0 i word
    local -a server
    for ((i = 1; i < COMP_CWORD; i++)); do
        case ${COMP_WORDS[i]} in
            -L) server=(-L "${COMP_WORDS[i+1]}"); ((i++)) ;;
            --timeout | --session) ((i++)) ;;
            -*) ;;
            *) if [ -z "$sub" ]; then sub=${COMP_WORDS[i]}; else given=1; fi ;;
        esac
    done
    case $sub:$prev in
        attach:-t) kind=sessions ;;
        open:--timeout | open:--session | run:--timeout | run:--session) ;;
        open:* | run:*) [ "$given" = 0 ] && kind=targets ;;
    esac
    if [ -n "$kind" ] && [ "${cur#-}" = "$cur" ]; then
        COMPREPLY=()
        while IFS= read -r word; do
            case $word in
                "$cur"*)
                    # As it has to be typed: a name may have a space or a `&` in it.
                    printf -v word %q "$word"
                    COMPREPLY+=("$word")
                    ;;
            esac
        done < <(peermux "${server[@]}" complete-words "$kind" 2>/dev/null)
        return
    fi
    _peermux "$@"
}
complete -F _peermux_words -o bashdefault -o default peermux
"#;

const ZSH: &str = r#"
_peermux_words() {
    local sub= kind= given=0 i
    local -a server
    for ((i = 2; i < CURRENT; i++)); do
        case $words[i] in
            -L) server=(-L $words[i+1]); ((i++)) ;;
            --timeout | --session) ((i++)) ;;
            -*) ;;
            *) if [[ -z $sub ]]; then sub=$words[i]; else given=1; fi ;;
        esac
    done
    case $sub:$words[CURRENT-1] in
        attach:-t) kind=sessions ;;
        open:--timeout | open:--session | run:--timeout | run:--session) ;;
        open:* | run:*) [[ $given = 0 ]] && kind=targets ;;
    esac
    if [[ -n $kind && $words[CURRENT] != -* ]]; then
        local -a found
        found=(${(f)"$(peermux $server complete-words $kind 2>/dev/null)"})
        compadd -a found
        return
    fi
    _peermux "$@"
}
compdef _peermux_words peermux
"#;

const FISH: &str = r#"
function __peermux_wants
    set -l sub
    set -l given 0
    set -l skip 0
    set -l last
    for word in (commandline -opc)[2..-1]
        set last $word
        if test $skip = 1
            set skip 0
            continue
        end
        switch $word
            case -L --timeout --session
                set skip 1
            case '-*'
            case '*'
                if test -z "$sub"
                    set sub $word
                else
                    set given 1
                end
        end
    end
    switch $argv[1]
        case sessions
            test "$sub" = attach; and test "$last" = -t
        case targets
            contains -- "$sub" open run; and test $given = 0; and test $skip = 0
    end
end
complete -c peermux -n "__peermux_wants sessions" -x -a "(peermux complete-words sessions 2>/dev/null)"
complete -c peermux -n "__peermux_wants targets" -f -a "(peermux complete-words targets 2>/dev/null)"
"#;

/// The command as the scripts and the manual page are to have it: without
/// the parts that are peermux's own business (clap leaves those out of
/// its help only).
fn shown(cmd: &clap::Command) -> clap::Command {
    let mut out = clap::Command::new("peermux")
        .version(env!("CARGO_PKG_VERSION"))
        .args(cmd.get_arguments().cloned())
        .subcommands(cmd.get_subcommands().filter(|s| !s.is_hide_set()).cloned());
    if let Some(about) = cmd.get_about() {
        out = out.about(about.clone());
    }
    if let Some(about) = cmd.get_long_about() {
        out = out.long_about(about.clone());
    }
    out
}

pub fn script(shell: Shell, cmd: clap::Command) -> anyhow::Result<()> {
    let mut cmd = shown(&cmd);
    let (gen_shell, more) = match shell {
        Shell::Bash => (clap_complete::Shell::Bash, BASH),
        Shell::Zsh => (clap_complete::Shell::Zsh, ZSH),
        Shell::Fish => (clap_complete::Shell::Fish, FISH),
    };
    let mut out = Vec::new();
    clap_complete::generate(gen_shell, &mut cmd, "peermux", &mut out);
    out.extend_from_slice(more.as_bytes());
    std::io::stdout().write_all(&out)?;
    Ok(())
}

pub fn man(cmd: clap::Command) -> anyhow::Result<()> {
    let mut out = Vec::new();
    clap_mangen::Man::new(shown(&cmd)).render(&mut out)?;
    std::io::stdout().write_all(&out)?;
    Ok(())
}

/// A word a shell can be offered: on one line, nothing in it that is not
/// to be seen, and not to be taken for an option.
fn plain(word: &str) -> bool {
    !word.is_empty() && !word.starts_with('-') && word.chars().all(|c| !c.is_control())
}

/// One to a line. Nothing, and no complaint, where there is nothing to
/// offer: no server is started to be asked.
pub async fn words(server: &str, kind: Words) {
    let found: Vec<String> = match kind {
        Words::Sessions => crate::control::tree(server).await.map(|all| all.into_iter().map(|s| s.name).collect()).unwrap_or_default(),
        Words::Targets => {
            let mut all = crate::config::ssh_hosts();
            all.extend(crate::alias::listed().into_iter().map(|(name, _)| format!("+{name}")));
            all
        }
    };
    let mut out = String::new();
    for word in found.iter().filter(|w| plain(w)) {
        out.push_str(word);
        out.push('\n');
    }
    let _ = std::io::stdout().write_all(out.as_bytes());
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_plain_words_are_offered() {
        assert!(plain("work") && plain("+prod") && plain("user@host") && plain("two words") && plain("R&D"));
        for bad in ["", "a\nb", "a\tb", "a\x1b[31m", "-t"] {
            assert!(!plain(bad), "{bad:?}");
        }
    }
}
