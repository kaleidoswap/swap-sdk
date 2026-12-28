#!/usr/bin/env bash
# Carry the sources `ubrn` generates from the Android build to the iOS build.
#
#   generated-sources.sh pack <tar>    archive what this build generated
#   generated-sources.sh merge <tar>   compare an archive with this build, then
#                                      add the files only the archive has
#
# Run from packages/react-native. `merge` fails when a file exists on both
# sides with different contents, and changes nothing in that case.
set -euo pipefail

mode="${1:?usage: generated-sources.sh pack|merge <tar>}"
archive="${2:?usage: generated-sources.sh pack|merge <tar>}"

# Everything `ubrn build <platform> --and-generate` writes, minus the compiled
# libraries, which travel in the native archives.
generated_files() {
  local roots=()
  local root
  for root in cpp src/generated android ios; do
    [ -d "${root}" ] && roots+=("${root}")
  done
  find "${roots[@]}" src -maxdepth 100 -type f \
    \( -path 'cpp/*' -o -path 'src/generated/*' -o -path 'android/*' \
       -o -path 'ios/*' -o -path 'src/Native*' -o -path 'src/index.ts' \
       -o -path 'src/index.tsx' \) \
    ! -path 'android/src/main/jniLibs/*' \
    ! -path 'android/build/*' \
    ! -path 'ios/build/*' \
    | LC_ALL=C sort -u
  find . -maxdepth 1 -type f -name '*.podspec' | sed 's|^\./||' | LC_ALL=C sort
}

case "${mode}" in
  pack)
    list="$(mktemp)"
    generated_files > "${list}"
    if ! [ -s "${list}" ]; then
      echo "::error::no generated sources to pack" >&2
      exit 1
    fi
    tar -cf "${archive}" -T "${list}"
    echo "packed $(wc -l < "${list}" | tr -d ' ') generated files"
    ;;
  merge)
    staging="$(mktemp -d)"
    tar -xf "${archive}" -C "${staging}"
    different=()
    added=()
    same=0
    while IFS= read -r file; do
      if [ -e "${file}" ]; then
        if cmp -s "${staging}/${file}" "${file}"; then
          same=$((same + 1))
        else
          different+=("${file}")
        fi
      else
        added+=("${file}")
      fi
    done < <(cd "${staging}" && find . -type f | sed 's|^\./||' | LC_ALL=C sort)

    if [ "${#different[@]}" -gt 0 ]; then
      for file in "${different[@]}"; do
        echo "::error::${file} differs between the Android and the iOS build"
        diff -u "${staging}/${file}" "${file}" | head -n 60 || true
      done
      exit 1
    fi
    if [ "${same}" -eq 0 ]; then
      echo "::error::the two builds share no generated file, so nothing was compared" >&2
      exit 1
    fi
    for file in ${added[@]+"${added[@]}"}; do
      mkdir -p "$(dirname "${file}")"
      cp "${staging}/${file}" "${file}"
    done
    echo "${same} generated files identical in both builds; added ${#added[@]} Android-only files"
    ;;
  *)
    echo "usage: generated-sources.sh pack|merge <tar>" >&2
    exit 2
    ;;
esac
