# fzp key bindings for fish. Load with: fzp --fish | source

if not status is-interactive
    exit 0
end

function __fzp_cmd
    if set -q FZP_CMD; and test -n "$FZP_CMD"
        echo $FZP_CMD
    else
        echo fzp
    end
end

function __fzp_default_opts
    set -l base_opts "$FZP_DEFAULT_OPTS"
    if not set -q FZP_DEFAULT_OPTS; and set -q FZF_DEFAULT_OPTS
        set base_opts "$FZF_DEFAULT_OPTS"
    end
    printf '%s\n' "$argv[1] $base_opts $argv[2]"
end

# Ctrl-T: insert selected file and directory paths at cursor.
function fzp-file-widget -d "List files and folders with fzp"
    set -l fzp_cmd (__fzp_cmd)
    set -l opts (__fzp_default_opts "--height=40% --layout=reverse --multi" "$FZP_CTRL_T_OPTS")
    set -l result
    if set -q FZP_CTRL_T_COMMAND; and test -n "$FZP_CTRL_T_COMMAND"
        eval $FZP_CTRL_T_COMMAND 2>/dev/null | env FZP_DEFAULT_OPTS="$opts" $fzp_cmd | while read -l line
            set result $result $line
        end
    else
        env FZP_DEFAULT_OPTS="$opts" $fzp_cmd --walker=file,dir,follow,hidden | while read -l line
            set result $result $line
        end
    end
    if test -n "$result"
        for item in $result
            commandline -it -- (string escape -- $item)' '
        end
    end
    commandline -f repaint
end

# Alt-C: cd into the selected directory.
function fzp-cd-widget -d "Change directory with fzp"
    set -l fzp_cmd (__fzp_cmd)
    set -l opts (__fzp_default_opts "--height=40% --layout=reverse" "$FZP_ALT_C_OPTS")
    set -l result
    if set -q FZP_ALT_C_COMMAND; and test -n "$FZP_ALT_C_COMMAND"
        set result (eval $FZP_ALT_C_COMMAND 2>/dev/null | env FZP_DEFAULT_OPTS="$opts" $fzp_cmd)
    else
        set result (env FZP_DEFAULT_OPTS="$opts" $fzp_cmd --walker=dir,follow,hidden)
    end
    if test -n "$result"
        builtin cd -- $result
    end
    commandline -f repaint
end

# Ctrl-R: search command history with fzp.
function fzp-history-widget -d "Show command history with fzp"
    set -l fzp_cmd (__fzp_cmd)
    set -l opts (__fzp_default_opts "--read0 --tac --scheme=history --height=40% --layout=reverse" "$FZP_CTRL_R_OPTS")
    set -l result (history -z --reverse | env FZP_DEFAULT_OPTS="$opts" $fzp_cmd --query=(commandline) | string collect)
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
