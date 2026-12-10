# fzp key bindings for fish. Load with: fzp --fish | source

if not status is-interactive
    exit 0
end

function __fzp_cmd
    if set -q FZP_CMD; and test -n "$FZP_CMD"
        printf '%s\n' "$FZP_CMD"
    else
        echo fzp
    end
end

function __fzp_default_opts
    set -l base_opts ""
    if set -q FZP_DEFAULT_OPTS
        set base_opts (string join ' ' -- $FZP_DEFAULT_OPTS | string collect)
    else if set -q FZF_DEFAULT_OPTS
        set base_opts (string join ' ' -- $FZF_DEFAULT_OPTS | string collect)
    end
    printf '%s' "$argv[1] $base_opts $argv[2]"
end

# Ctrl-T: insert selected file and directory paths at cursor.
function fzp-file-widget -d "List files and folders with fzp"
    set -l fzp_cmd (__fzp_cmd)
    set -l result
    if set -q FZP_CTRL_T_COMMAND; and test -n "$FZP_CTRL_T_COMMAND"
        set -l opts (__fzp_default_opts "--height=40% --layout=reverse --multi" "$FZP_CTRL_T_OPTS" | string collect)
        eval $FZP_CTRL_T_COMMAND 2>/dev/null | env FZP_DEFAULT_OPTS="$opts" $fzp_cmd --print0 | while read -lz line
            set -a result $line
        end
    else
        set -l opts (__fzp_default_opts "--walker=file,dir,follow,hidden --height=40% --layout=reverse --multi" "$FZP_CTRL_T_OPTS" | string collect)
        env FZP_DEFAULT_OPTS="$opts" $fzp_cmd --print0 | while read -lz line
            set -a result $line
        end
    end
    if test (count $result) -gt 0
        for item in $result
            commandline -it -- (string escape -- $item)' '
        end
    end
    commandline -f repaint
end

# Alt-C: cd into the selected directory.
function fzp-cd-widget -d "Change directory with fzp"
    set -l fzp_cmd (__fzp_cmd)
    set -l result
    if set -q FZP_ALT_C_COMMAND; and test -n "$FZP_ALT_C_COMMAND"
        set -l opts (__fzp_default_opts "--height=40% --layout=reverse" "$FZP_ALT_C_OPTS" | string collect)
        eval $FZP_ALT_C_COMMAND 2>/dev/null | env FZP_DEFAULT_OPTS="$opts" $fzp_cmd --no-multi --print0 | read -z result
    else
        set -l opts (__fzp_default_opts "--walker=dir,follow,hidden --height=40% --layout=reverse" "$FZP_ALT_C_OPTS" | string collect)
        env FZP_DEFAULT_OPTS="$opts" $fzp_cmd --no-multi --print0 | read -z result
    end
    if test -n "$result"
        builtin cd -- $result
    end
    commandline -f repaint
end

# Ctrl-R: search command history with fzp.
function fzp-history-widget -d "Show command history with fzp"
    set -l fzp_cmd (__fzp_cmd)
    set -l opts (__fzp_default_opts "--tac --scheme=history --height=40% --layout=reverse" "$FZP_CTRL_R_OPTS" | string collect)
    set -l result (history -z --reverse | env FZP_DEFAULT_OPTS="$opts" $fzp_cmd --read0 --no-multi --query=(commandline | string collect) | string collect)
    if test -n "$result"
        commandline -r -- $result
    end
    commandline -f repaint
end

bind \ct fzp-file-widget
bind \cr fzp-history-widget
bind \ec fzp-cd-widget

if bind -M insert >/dev/null 2>&1
    bind -M insert \ct fzp-file-widget
    bind -M insert \cr fzp-history-widget
    bind -M insert \ec fzp-cd-widget
end
