# Types $1 into an interactive zsh, presses Tab where the | is, and prints the line.
zmodload zsh/zpty
out=$(mktemp)
zpty shell zsh -f -i
zpty -w shell "autoload -U compinit && compinit -u -D; setopt complete_in_word; bindkey -e; bindkey '^I' complete-word"
zpty -w shell "save() { print -r -- \$BUFFER > $out }; zle -N save; bindkey '^X' save"
sleep 1
after=${1#*\|}
back=${after//?/$'\x02'}
zpty -w -n shell "${1%%\|*}$after$back"$'\t\x18'
for i in {1..50}; do [[ -s $out ]] && break; sleep 0.1; done
cat $out
zpty -d shell
