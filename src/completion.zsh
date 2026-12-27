#compdef agogica
# `agogica --bpaf-complete-style-zsh` is not used: it runs `eval` on the typed words and sources the
# reply, which in revision 7 may hold the current word unquoted. Revision 1 replies with
# `value<TAB>help` lines, which are only read here.
local line
local -a values descriptions
for line in ${(f)"$(@agogica@ --bpaf-complete-rev=1 "${(@)words[2,CURRENT-1]}" "$PREFIX" 2>/dev/null)"}; do
    [[ -n ${line%%$'\t'*} ]] || continue
    values+=("${line%%$'\t'*}")
    descriptions+=("${line/$'\t'/  -- }")
done
if (( $#values )); then
    compadd -l -d descriptions -a values
elif [[ $words[2] == check ]] && (( CURRENT == 3 )); then
    _files -g '*.toml'
fi
