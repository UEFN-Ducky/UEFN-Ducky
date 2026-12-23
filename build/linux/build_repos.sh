#!/usr/bin/env bash
# The signed apt + dnf repos of every .deb and .rpm in a folder, on a CI runner:
#   build_repos.sh <folder with the packages> <repo folder to make> <dry run: true|false>
# Signs with LINUX_REPO_GPG_PRIVATE_KEY (and _PASSPHRASE); a dry run without it takes a
# throwaway key, a real one stops.
set -euo pipefail
packages="$1" repo="$2" dry_run="$3"
sudo apt-get update
sudo apt-get install -y apt-utils createrepo-c gnupg
python -m pip install cryptography
mkdir -p "$repo"
if [ -n "${LINUX_REPO_GPG_PRIVATE_KEY:-}" ]; then
  export GNUPGHOME="$(mktemp -d)"
  printf '%s' "$LINUX_REPO_GPG_PRIVATE_KEY" | gpg --batch --import
  # Armored: the site's install commands dearmor it; the Store takes no other root file.
  gpg --batch --armor --export > "$repo/uefn-ducky.gpg"
  unset GNUPGHOME
elif [ "$dry_run" = "true" ]; then
  echo "::notice::dry run without LINUX_REPO_GPG_PRIVATE_KEY: throwaway CI key"
  export DUCKY_REPO_SIGNER="bash $PWD/build/linux/deb/test_repo_signer.sh" GNUPGHOME="$RUNNER_TEMP/gnupg"
else
  echo "LINUX_REPO_GPG_PRIVATE_KEY is not set: the apt/dnf repos must be signed"; exit 1
fi
bash build/linux/deb/build_apt_repo.sh "$repo/apt" "$packages"/*.deb
bash build/linux/rpm/build_dnf_repo.sh "$repo/rpm" "$packages"/*.rpm
cp build/linux/rpm/uefn-ducky.repo "$repo/rpm/"
if [ -n "${DUCKY_REPO_SIGNER:-}" ]; then
  cp "$GNUPGHOME/repo.asc" "$repo/uefn-ducky.gpg"
fi
find "$repo" -type f | sort
