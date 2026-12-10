# fzp key bindings for bash. Load with: eval "$(fzp --bash)"

[[ $- == *i* ]] || return

__fzp_cmd() {
  printf '%s\n' "${FZP_CMD:-fzp}"
}

# Ctrl-T: paste selected file and directory paths into the command line.
__fzp_select__() {
  local fzp_cmd opts item output=""
  fzp_cmd="$(__fzp_cmd)"
  if [[ -n "${FZP_CTRL_T_COMMAND:-}" ]]; then
    opts="--height=40% --layout=reverse --multi ${FZP_DEFAULT_OPTS-${FZF_DEFAULT_OPTS-}} ${FZP_CTRL_T_OPTS-}"
    while IFS= read -r -d '' item; do
      output+="$(printf '%q ' "$item")"
    done < <(eval "$FZP_CTRL_T_COMMAND" 2>/dev/null | FZP_DEFAULT_OPTS="$opts" "$fzp_cmd" --print0)
  else
    opts="--walker=file,dir,follow,hidden --height=40% --layout=reverse --multi ${FZP_DEFAULT_OPTS-${FZF_DEFAULT_OPTS-}} ${FZP_CTRL_T_OPTS-}"
    while IFS= read -r -d '' item; do
      output+="$(printf '%q ' "$item")"
    done < <(FZP_DEFAULT_OPTS="$opts" "$fzp_cmd" --print0)
  fi
  if [[ -n "$output" ]]; then
    READLINE_LINE="${READLINE_LINE:0:$READLINE_POINT}${output}${READLINE_LINE:$READLINE_POINT}"
    READLINE_POINT=$(( READLINE_POINT + ${#output} ))
  fi
}

# Alt-C: cd into the selected directory.
__fzp_cd__() {
  local fzp_cmd opts dir=""
  fzp_cmd="$(__fzp_cmd)"
  if [[ -n "${FZP_ALT_C_COMMAND:-}" ]]; then
    opts="--height=40% --layout=reverse ${FZP_DEFAULT_OPTS-${FZF_DEFAULT_OPTS-}} ${FZP_ALT_C_OPTS-}"
    IFS= read -r -d '' dir < <(eval "$FZP_ALT_C_COMMAND" 2>/dev/null | FZP_DEFAULT_OPTS="$opts" "$fzp_cmd" --no-multi --print0)
  else
    opts="--walker=dir,follow,hidden --height=40% --layout=reverse ${FZP_DEFAULT_OPTS-${FZF_DEFAULT_OPTS-}} ${FZP_ALT_C_OPTS-}"
    IFS= read -r -d '' dir < <(FZP_DEFAULT_OPTS="$opts" "$fzp_cmd" --no-multi --print0)
  fi
  if [[ -n "$dir" ]]; then
    printf 'builtin cd -- %q' "$dir"
  fi
}

# Ctrl-R: paste the selected command from history into the command line.
__fzp_history__() {
  local fzp_cmd opts output
  fzp_cmd="$(__fzp_cmd)"
  opts="--tac --scheme=history --height=40% --layout=reverse ${FZP_DEFAULT_OPTS-${FZF_DEFAULT_OPTS-}} ${FZP_CTRL_R_OPTS-}"
  output="$(HISTTIMEFORMAT= builtin history | LC_ALL=C sed -E 's/^[[:space:]]*[0-9]+[* ] //' | FZP_DEFAULT_OPTS="$opts" "$fzp_cmd" --no-multi --query="$READLINE_LINE")"
  if [[ -n "$output" ]]; then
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

bind -m emacs-standard '"\er": redraw-current-line'
bind -m emacs-standard '"\C-z": vi-editing-mode'
bind -m vi-command '"\C-z": emacs-editing-mode'
bind -m vi-insert '"\C-z": emacs-editing-mode'

bind -m emacs-standard '"\ec": " \C-b\C-k \C-u`__fzp_cd__`\e\C-e\er\C-m\C-y\C-h\e \C-y\ey\C-x\C-x\C-d"'
bind -m vi-insert '"\ec": "\C-z\ec\C-z"'
bind -m vi-command '"\ec": "\C-z\ec\C-z"'
