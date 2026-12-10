# fzp key bindings for bash. Load with: eval "$(fzp --bash)"

[[ $- == *i* ]] || return

__fzp_cmd() {
  echo "${FZP_CMD:-fzp}"
}

# Ctrl-T: paste selected file and directory paths into the command line.
__fzp_select__() {
  local fzp_cmd opts
  fzp_cmd="$(__fzp_cmd)"
  opts="--height=40% --layout=reverse --multi ${FZP_DEFAULT_OPTS:-${FZF_DEFAULT_OPTS:-}} ${FZP_CTRL_T_OPTS:-}"
  local selected item output=""
  if [[ -n "${FZP_CTRL_T_COMMAND:-}" ]]; then
    selected="$(eval "$FZP_CTRL_T_COMMAND" 2>/dev/null | FZP_DEFAULT_OPTS="$opts" "$fzp_cmd")"
  else
    selected="$(FZP_DEFAULT_OPTS="$opts" "$fzp_cmd" --walker=file,dir,follow,hidden)"
  fi
  while IFS= read -r item; do
    [[ -n "$item" ]] && output+="$(printf '%q ' "$item")"
  done <<< "$selected"
  if [[ -n "$output" ]]; then
    READLINE_LINE="${READLINE_LINE:0:$READLINE_POINT}${output}${READLINE_LINE:$READLINE_POINT}"
    READLINE_POINT=$(( READLINE_POINT + ${#output} ))
  fi
}

# Alt-C: cd into the selected directory.
__fzp_cd__() {
  local fzp_cmd opts dir
  fzp_cmd="$(__fzp_cmd)"
  opts="--height=40% --layout=reverse ${FZP_DEFAULT_OPTS:-${FZF_DEFAULT_OPTS:-}} ${FZP_ALT_C_OPTS:-}"
  if [[ -n "${FZP_ALT_C_COMMAND:-}" ]]; then
    dir="$(eval "$FZP_ALT_C_COMMAND" 2>/dev/null | FZP_DEFAULT_OPTS="$opts" "$fzp_cmd")"
  else
    dir="$(FZP_DEFAULT_OPTS="$opts" "$fzp_cmd" --walker=dir,follow,hidden)"
  fi
  if [[ -n "$dir" ]]; then
    printf 'builtin cd -- %q' "$dir"
  fi
}

# Ctrl-R: paste the selected command from history into the command line.
__fzp_history__() {
  local fzp_cmd opts output
  fzp_cmd="$(__fzp_cmd)"
  opts="--tac --scheme=history --height=40% --layout=reverse --with-nth=2.. ${FZP_DEFAULT_OPTS:-${FZF_DEFAULT_OPTS:-}} ${FZP_CTRL_R_OPTS:-}"
  output="$(HISTTIMEFORMAT= builtin history | FZP_DEFAULT_OPTS="$opts" "$fzp_cmd" --query="$READLINE_LINE")"
  if [[ -n "$output" ]]; then
    output="$(printf '%s\n' "$output" | sed -E 's/^[[:space:]]*[0-9]+[*[:space:]]+//')"
    READLINE_LINE="$output"
    READLINE_POINT=${#READLINE_LINE}
  fi
}

bind -m emacs-standard -x '"\C-t": __fzp_select__'
bind -m vi-insert -x '"\C-t": __fzp_select__'
bind -m vi-command -x '"\C-t": __fzp_select__'

bind -m emacs-standard -x '"\C-r": __fzp_history__'
bind -m vi-insert -x '"\C-r": __fzp_history__'
bind -m vi-command -x '"\C-r": __fzp_history__'

bind -m emacs-standard '"\ec": " \C-b\C-k \C-u`__fzp_cd__`\e\C-e\er\C-m\C-y\C-h\e \C-y\ey\C-x\C-x\C-d"'
bind -m vi-insert '"\ec": "\C-z\ec\C-z"'
bind -m vi-command '"\ec": "\C-z\ec\C-z"'
