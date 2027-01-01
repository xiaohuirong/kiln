# Run inside a namespace. stdout carries NUL-delimited metadata only.
CARCH=$1
startdir=$PWD
srcdir=$PWD/src
pkgdir=$PWD/pkg
source "${3:-./PKGBUILD}" >&2 || exit 1
if [[ -n ${pkgbase:-} ]]; then
    printf 'pkgbase\0%s\0' "$pkgbase"
fi
for _kiln_pkg in "${pkgname[@]}"; do
    if [[ -n $_kiln_pkg ]]; then
        printf 'pkgname\0%s\0' "$_kiln_pkg"
    fi
done
for _kiln_var in $(compgen -A variable -- source); do
    case $_kiln_var in
        source) ;;
        source_*) [[ $2 == '*' || $_kiln_var == "source_$1" ]] || continue ;;
        *) continue ;;
    esac
    declare -n _kiln_sources="$_kiln_var"
    for _kiln_src in "${_kiln_sources[@]}"; do
        printf 'source\0%s\0' "$_kiln_src"
    done
    unset -n _kiln_sources
done
for _kiln_var in install changelog; do
    if [[ -n ${!_kiln_var} ]]; then
        printf 'file\0%s\0' "${!_kiln_var}"
    fi
done
if declare -F pkgver >/dev/null; then
    printf 'pkgver\0yes\0'
fi
printf 'end\0yes\0'
