# fzp key bindings for zsh. Load with: eval "$(fzp --zsh)"

[[ -o interactive ]] || return

__fzp_cmd() {
  echo "${FZP_CMD:-fzp}"
}

# Ctrl-T: paste selected file and directory paths into the command line.
__fzp_file_select() {
  local cmd="${FZP_CTRL_T_COMMAND:-}"
  local fzp_cmd="$(__fzp_cmd)"
  local opts="--height=40% --layout=reverse --multi ${FZP_DEFAULT_OPTS:-${FZF_DEFAULT_OPTS:-}} ${FZP_CTRL_T_OPTS:-}"
  local item
  setopt localoptions pipefail no_aliases 2>/dev/null
  if [[ -n "$cmd" ]]; then
    eval "$cmd" 2>/dev/null | FZP_DEFAULT_OPTS="$opts" "$fzp_cmd"
  else
    FZP_DEFAULT_OPTS="$opts" "$fzp_cmd" --walker=file,dir,follow,hidden
  fi | while IFS= read -r item; do
    echo -n "${(q)item} "
  done
  local ret=$?
  echo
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
  local cmd="${FZP_ALT_C_COMMAND:-}"
  local fzp_cmd="$(__fzp_cmd)"
  local opts="--height=40% --layout=reverse ${FZP_DEFAULT_OPTS:-${FZF_DEFAULT_OPTS:-}} ${FZP_ALT_C_OPTS:-}"
  local dir
  setopt localoptions pipefail no_aliases 2>/dev/null
  if [[ -n "$cmd" ]]; then
    dir="$(eval "$cmd" 2>/dev/null | FZP_DEFAULT_OPTS="$opts" "$fzp_cmd")"
  else
    dir="$(FZP_DEFAULT_OPTS="$opts" "$fzp_cmd" --walker=dir,follow,hidden)"
  fi
  if [[ -z "$dir" ]]; then
    zle redisplay
    return 0
  fi
  zle push-line
  BUFFER="builtin cd -- ${(q)dir}"
  zle accept-line
  local ret=$?
  unset dir
  zle reset-prompt
  return $ret
}
zle -N fzp-cd-widget
bindkey -M emacs '\ec' fzp-cd-widget
bindkey -M vicmd '\ec' fzp-cd-widget
bindkey -M viins '\ec' fzp-cd-widget

# Ctrl-R: paste the selected command from history into the command line.
fzp-history-widget() {
  local selected num
  local fzp_cmd="$(__fzp_cmd)"
  local opts="--tac --scheme=history --height=40% --layout=reverse --with-nth=2.. ${FZP_DEFAULT_OPTS:-${FZF_DEFAULT_OPTS:-}} ${FZP_CTRL_R_OPTS:-}"
  setopt localoptions noglobsubst noposixbuiltins pipefail no_aliases 2>/dev/null
  selected=( $(fc -l 1 | FZP_DEFAULT_OPTS="$opts" "$fzp_cmd" --query="$LBUFFER") )
  local ret=$?
  if [[ -n "$selected" ]]; then
    num=$selected[1]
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
