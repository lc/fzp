# fzp key bindings for zsh. Load with: eval "$(fzp --zsh)"

[[ -o interactive ]] || return

__fzp_cmd() {
  print -r -- "${FZP_CMD:-fzp}"
}

# Ctrl-T: paste selected file and directory paths into the command line.
__fzp_file_select() {
  emulate -L zsh
  setopt pipefail no_aliases 2>/dev/null
  local cmd="${FZP_CTRL_T_COMMAND:-}"
  local fzp_cmd="$(__fzp_cmd)"
  local opts item
  if [[ -n "$cmd" ]]; then
    opts="--height=40% --layout=reverse --multi ${FZP_DEFAULT_OPTS-${FZF_DEFAULT_OPTS-}} ${FZP_CTRL_T_OPTS-}"
    eval "$cmd" 2>/dev/null | FZP_DEFAULT_OPTS="$opts" "$fzp_cmd" --print0
  else
    opts="--walker=file,dir,follow,hidden --height=40% --layout=reverse --multi ${FZP_DEFAULT_OPTS-${FZF_DEFAULT_OPTS-}} ${FZP_CTRL_T_OPTS-}"
    FZP_DEFAULT_OPTS="$opts" "$fzp_cmd" --print0
  fi | while IFS= read -r -d '' item; do
    print -rn -- "${(q)item} "
  done
  local ret=$?
  print
  return $ret
}

fzp-file-widget() {
  LBUFFER="${LBUFFER}$(__fzp_file_select)"
  local ret=$?
  zle reset-prompt
  return $ret
}
zle -N fzp-file-widget
bindkey -M emacs '^T' fzp-file-widget
bindkey -M vicmd '^T' fzp-file-widget
bindkey -M viins '^T' fzp-file-widget

# Alt-C: cd into the selected directory.
fzp-cd-widget() {
  emulate -L zsh
  setopt pipefail no_aliases 2>/dev/null
  local cmd="${FZP_ALT_C_COMMAND:-}"
  local fzp_cmd="$(__fzp_cmd)"
  local opts dir=""
  if [[ -n "$cmd" ]]; then
    opts="--height=40% --layout=reverse ${FZP_DEFAULT_OPTS-${FZF_DEFAULT_OPTS-}} ${FZP_ALT_C_OPTS-}"
    IFS= read -r -d '' dir < <(eval "$cmd" 2>/dev/null | FZP_DEFAULT_OPTS="$opts" "$fzp_cmd" --no-multi --print0)
  else
    opts="--walker=dir,follow,hidden --height=40% --layout=reverse ${FZP_DEFAULT_OPTS-${FZF_DEFAULT_OPTS-}} ${FZP_ALT_C_OPTS-}"
    IFS= read -r -d '' dir < <(FZP_DEFAULT_OPTS="$opts" "$fzp_cmd" --no-multi --print0)
  fi
  if [[ -z "$dir" ]]; then
    zle redisplay
    return 0
  fi
  builtin cd -q -- "$dir"
  local ret=$?
  zle reset-prompt
  return $ret
}
zle -N fzp-cd-widget
bindkey -M emacs '\ec' fzp-cd-widget
bindkey -M vicmd '\ec' fzp-cd-widget
bindkey -M viins '\ec' fzp-cd-widget

# Ctrl-R: paste the selected command from history into the command line.
fzp-history-widget() {
  emulate -L zsh
  setopt noglobsubst noposixbuiltins pipefail no_aliases 2>/dev/null
  local selected num
  local fzp_cmd="$(__fzp_cmd)"
  local opts="--tac --scheme=history --height=40% --layout=reverse ${FZP_DEFAULT_OPTS-${FZF_DEFAULT_OPTS-}} ${FZP_CTRL_R_OPTS-}"
  selected=( $(fc -l 1 | FZP_DEFAULT_OPTS="$opts" "$fzp_cmd" --delimiter='\s+' --with-nth=2.. --no-multi --query="$LBUFFER") )
  local ret=$?
  if [[ -n "$selected" ]]; then
    num=${selected[1]%\*}
    if [[ -n "$num" ]]; then
      zle vi-fetch-history -n "$num"
    fi
  fi
  zle reset-prompt
  return $ret
}
zle -N fzp-history-widget
bindkey -M emacs '^R' fzp-history-widget
bindkey -M vicmd '^R' fzp-history-widget
bindkey -M viins '^R' fzp-history-widget
