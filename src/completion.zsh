#compdef agogica
# `agogica --bpaf-complete-style-zsh` is not used: it runs `eval` on the typed words and sources the
# reply, which in revision 7 may hold the current word unquoted. Revision 1 replies with
# `value<TAB>help` lines, which are only read here.
local line value
local -a values descriptions assignments
for line in ${(f)"$('@agogica@' --bpaf-complete-rev=1 "${(@)words[2,CURRENT-1]}" "$PREFIX" 2>/dev/null)"}; do
    value=${line%%$'\t'*}
    # Options only once a - is typed, so that a bare Tab offers what must be given.
    [[ $value == -* && $PREFIX != -* ]] && continue
    if [[ $value == *= ]]; then
        assignments+=("$value")
    elif [[ -n $value ]]; then
        values+=("$value")
        descriptions+=("${line/$'\t'/  -- }")
    fi
done
if (( $#values + $#assignments )); then
    (( $#values )) && compadd -l -d descriptions -a values
    # The value follows the = at once.
    (( $#assignments )) && compadd -S '' -a assignments
elif [[ $words[2] == check ]] && (( CURRENT == 3 )); then
    _files -g '*.toml'
fi
