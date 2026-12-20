_kiln_pin_git_sources() {
    local -A _pins=()
    while (( $# )); do
        _pins["$1"]=$2
        shift 2
    done

    local _array _index _entry _url _ref _query
    for _array in $(compgen -A variable -- source); do
        case $_array in source|source_*) ;; *) continue ;; esac
        local -n _values="$_array"
        for _index in "${!_values[@]}"; do
            _entry=${_values[_index]}
            _url=${_entry#*::}
            case $_url in git+*://*|git://*) ;; *) continue ;; esac
            if [[ ${_pins[$_entry]+present} ]]; then
                _values[_index]=${_pins[$_entry]}
            else
                _ref=${_url#*#}
                _ref=${_ref%%\?*}
                _query=${_url#*\?}
                _query=${_query%%#*}
                if [[ $_query == signed && $_ref == tag=* ]]; then
                    continue
                fi
                if [[ ! $_ref =~ ^commit=([[:xdigit:]]{40}|[[:xdigit:]]{64})$ ]]; then
                    printf 'Kiln: Git source has no pinned commit in %s\n' "$_array" >&2
                    return 1
                fi
            fi
        done
        unset -n _values
    done
}
