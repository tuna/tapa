#!/bin/sh

# Copyright (c) 2024 RapidStream Design Automation, Inc. and contributors.
# All rights reserved. The contributor(s) of this file has/have agreed to the
# RapidStream Contributor License Agreement.

# This script is used to install TAPA on the target machine.
#
# Usage:
#   ./install.sh [-q]
#   TAPA_LOCAL_PACKAGE=./path/to/tapa.tar.gz ./install.sh
#
# If the user runs this script with the root privilege, it will install the software
# in the /opt/tapa directory. It further creates symbolic links in the
# /usr/local/bin directory to the executables in the /opt/tapa directory to
# make the software available in the system path.
#
# Otherwise, if the user runs this script without the root privilege, it will install
# the software in the $HOME/.tapa directory. It further modifies the user's
# PATH environment variable to include the $HOME/.tapa directory.

# Treat unset variables as an error when substituting. And exit immediately if a
# pipeline returns non-zero status.
set -ue

# Default values for the installation options.
TAPA_LOCAL_PACKAGE="${TAPA_LOCAL_PACKAGE:-}"
TAPA_VERSION="${TAPA_VERSION:-latest}"
TAPA_DOWNLOAD_TMPFILE=""
TAPA_STAGE=""
# Set when --no-modify-path is passed. Distinct from MODIFY_PROFILE_PATH,
# which is already "no" by default for root because a root install reaches
# TAPA through symlinks and edits no user profile.
NO_MODIFY_PATH_REQUESTED="no"

if [ "$(id -u)" -eq 0 ]; then
  # Default to /opt/tapa if the user has the root privilege.
  TAPA_INSTALL_DIR="${TAPA_INSTALL_DIR:-/opt/tapa}"
  CREATE_SYMLINKS="yes"
  MODIFY_PROFILE_PATH="no"

else
  # Default to the user's home directory if the user does not have the root privilege.
  TAPA_INSTALL_DIR="${TAPA_INSTALL_DIR:-$HOME/.tapa}"
  CREATE_SYMLINKS="no"
  MODIFY_PROFILE_PATH="yes"

fi

VERBOSE="${VERBOSE:-yes}"
QUIET="${QUIET:-no}"

# Display the usage of this script.
usage() {
  cat <<EOF
install.sh - Install TAPA.

Usage: ./install.sh [OPTIONS]
       TAPA_LOCAL_PACKAGE=./tapa.tar.gz ./install.sh [OPTIONS]

Options:
  -t, --target <directory>     Specify the directory to install the software to.
      --no-create-symlinks     Do not create symbolic links in the system path.
      --no-modify-path         Do not modify the PATH environment variable.

  -V, --version <version>      Specify the TAPA version to download (default: latest).
                               Ignored if TAPA_LOCAL_PACKAGE is set.

  -q, --quiet                  Disable verbose output.
  -qq, --quiet-all             Disable most of the output.

  -h, --help                   Display this help message and exit.

Environment variables:
  TAPA_LOCAL_PACKAGE           Path to a local TAPA tarball (skips download).
  TAPA_VERSION                 Version to download (default: latest).
EOF
}

# Main function of this script.
main() {
  # Parse the command-line arguments.
  parse_args "$@"
  trap cleanup EXIT
  trap 'exit 1' HUP INT TERM

  if [ -z "$TAPA_LOCAL_PACKAGE" ]; then
    download_tapa_package
  fi

  # Display the installation options if the verbose mode is enabled.
  if [ "$VERBOSE" = "yes" ]; then
    echo "Please verify the specified installation options:"
    echo "  Local package:     $TAPA_LOCAL_PACKAGE"
    echo "  Install target:    $TAPA_INSTALL_DIR"
    echo "  Create symlinks:   $CREATE_SYMLINKS"
    echo "  Modify PATH:       $MODIFY_PROFILE_PATH"
    printf "Press Enter to continue, or Ctrl+C to cancel..."
    read -r _
  fi

  confirm_replacement

  # Display the installation message.
  if [ "$QUIET" = "no" ]; then
    echo "Installing TAPA to \"$TAPA_INSTALL_DIR\"..."
  fi

  install_tapa_package

  # Create symbolic links in the system path.
  create_symlinks

  # Modify the PATH environment variable.
  modify_profile_path
}

# Parse the command-line arguments.
parse_args() {
  while [ $# -gt 0 ]; do
    case "$1" in
    -t | --target)
      TAPA_INSTALL_DIR="$2"
      shift 2
      ;;
    --target=*)
      TAPA_INSTALL_DIR="${1#*=}"
      shift
      ;;
    --no-create-symlinks)
      CREATE_SYMLINKS="no"
      shift
      ;;
    --no-modify-path)
      MODIFY_PROFILE_PATH="no"
      NO_MODIFY_PATH_REQUESTED="yes"
      shift
      ;;
    -V | --version)
      TAPA_VERSION="$2"
      shift 2
      ;;
    --version=*)
      TAPA_VERSION="${1#*=}"
      shift
      ;;
    -q | --quiet)
      VERBOSE="no"
      shift
      ;;
    -qq | --quiet-all)
      VERBOSE="no"
      QUIET="yes"
      shift
      ;;
    -h | --help)
      usage
      exit 0
      ;;
    *)
      echo "Unknown option: $1"
      usage
      exit 1
      ;;
    esac
  done
}

confirm_replacement() {
  if [ "$VERBOSE" = "yes" ] && [ -d "$TAPA_INSTALL_DIR" ]; then
    printf "The installation directory already exists. Do you want to overwrite it? [y/N]: "
    read -r answer
    case "$answer" in
      y | Y) ;;
      *) echo "Aborted. No changes were made."; exit 1 ;;
    esac
  fi
}

# Download the TAPA package from GitHub Releases.
download_tapa_package() {
  # Release tags carry a v prefix; copying one from the releases page into
  # -V v0.1.x or TAPA_VERSION would otherwise compose a .../download/vv0.1.x/
  # URL that 404s. Stripped here, after both sources have been read.
  TAPA_VERSION="${TAPA_VERSION#v}"
  if [ "$TAPA_VERSION" = "latest" ]; then
    TAPA_URL="https://github.com/tuna/tapa/releases/latest/download/tapa.tar.gz"
  else
    TAPA_URL="https://github.com/tuna/tapa/releases/download/v${TAPA_VERSION}/tapa.tar.gz"
  fi
  if [ "$QUIET" = "no" ]; then
    echo "Downloading TAPA ${TAPA_VERSION} from: ${TAPA_URL}..."
  fi
  TAPA_DOWNLOAD_TMPFILE="$(mktemp /tmp/tapa-XXXXXX.tar.gz)"
  if command -v curl > /dev/null 2>&1; then
    if [ "$QUIET" = "yes" ]; then
      curl -fsSL -o "$TAPA_DOWNLOAD_TMPFILE" "$TAPA_URL"
    else
      curl -fL --progress-bar -o "$TAPA_DOWNLOAD_TMPFILE" "$TAPA_URL"
    fi
  elif command -v wget > /dev/null 2>&1; then
    wget -q -O "$TAPA_DOWNLOAD_TMPFILE" "$TAPA_URL" 2>&1 || wget -O "$TAPA_DOWNLOAD_TMPFILE" "$TAPA_URL"
  else
    echo "Error: Neither curl nor wget is available. Please install one of them."
    exit 1
  fi
  TAPA_LOCAL_PACKAGE="$TAPA_DOWNLOAD_TMPFILE"
}

cleanup() {
  if [ -n "$TAPA_DOWNLOAD_TMPFILE" ]; then
    rm -f -- "$TAPA_DOWNLOAD_TMPFILE"
  fi
  if [ -z "$TAPA_STAGE" ]; then
    return
  fi
  # An interruption or failed rename between the two moves leaves both
  # trees in staging. Restore the previous entry, including a symlink.
  if [ -d "$TAPA_STAGE/new" ] && { [ -e "$TAPA_STAGE/old" ] || [ -L "$TAPA_STAGE/old" ]; }; then
    if [ -e "$TAPA_INSTALL_DIR" ] || [ -L "$TAPA_INSTALL_DIR" ] || ! mv -T -- "$TAPA_STAGE/old" "$TAPA_INSTALL_DIR"; then
      echo "Previous installation retained at \"$TAPA_STAGE/old\"." >&2
      return
    fi
  fi
  rm -rf -- "$TAPA_STAGE"
}

install_tapa_package() {
  if [ ! -f "$TAPA_LOCAL_PACKAGE" ]; then
    echo "Error: Local package not found: \"$TAPA_LOCAL_PACKAGE\""
    exit 1
  fi

  # Extract the TAPA package.
  if [ "$VERBOSE" = "yes" ]; then
    echo "Extracting TAPA from: \"$TAPA_LOCAL_PACKAGE\" to: \"$TAPA_INSTALL_DIR\"..."
  elif [ "$QUIET" = "no" ]; then
    echo "Extracting TAPA..."
  fi
  target_name=$(basename -- "$TAPA_INSTALL_DIR")
  case "$target_name" in
    "" | / | . | ..) echo "Invalid installation directory: \"$TAPA_INSTALL_DIR\"" >&2; exit 1 ;;
  esac
  parent=$(dirname -- "$TAPA_INSTALL_DIR")
  mkdir -p -- "$parent"
  parent=$(CDPATH= cd -P -- "$parent" && pwd -P)
  TAPA_INSTALL_DIR="${parent%/}/$target_name"
  TAPA_STAGE=$(mktemp -d -- "$parent/.tapa-install.XXXXXXXX")
  mkdir "$TAPA_STAGE/new"
  tar -xzf "$TAPA_LOCAL_PACKAGE" -C "$TAPA_STAGE/new"
  binary="$TAPA_STAGE/new/usr/bin/tapa"
  if [ ! -f "$binary" ] || [ -L "$binary" ] || [ ! -x "$binary" ] || [ ! -d "$TAPA_STAGE/new/usr/share/tapa" ]; then
    echo "Error: Expected an executable usr/bin/tapa and a usr/share/tapa directory in the archive." >&2
    exit 1
  fi

  if [ -d "$TAPA_INSTALL_DIR" ]; then
    mv -T -- "$TAPA_INSTALL_DIR" "$TAPA_STAGE/old"
  fi
  mv -T -- "$TAPA_STAGE/new" "$TAPA_INSTALL_DIR"
}

# Create symbolic links in the system path.
create_symlinks() {
  if [ "$CREATE_SYMLINKS" = "yes" ]; then
    if [ "$QUIET" = "no" ]; then
      echo "Creating symbolic links in the system path \"/usr/local/bin\"..."
    fi

    # Create symbolic links for each executable in the installation directory.
    for bin in "$TAPA_INSTALL_DIR"/usr/bin/*; do
      # Skip the directories.
      if [ ! -f "$bin" ]; then
        continue
      fi

      bin_name="$(basename "$bin")"
      if [ "$VERBOSE" = "yes" ]; then
        echo "Creating symbolic link: \"/usr/local/bin/$bin_name\" -> \"$bin\"..."
      fi
      ln -sf "$bin" "/usr/local/bin/$bin_name"
    done

    # A system-wide install is reached through the symlinks above, so no
    # profile is edited and nothing records where TAPA actually lives. The
    # cosim runtime normally recovers that from the host binary's RUNPATH,
    # but TAPA_HOME is the documented override and the fallback on platforms
    # whose loader cannot report a resolved path. (A no-symlinks install
    # gets TAPA_HOME from the user's profile files instead, so this block
    # only runs on the symlink path at all; within it, writing every user's
    # shell startup still follows --no-modify-path.)
    if [ "$NO_MODIFY_PATH_REQUESTED" = "no" ] && [ -d /etc/profile.d ]; then
      if [ "$VERBOSE" = "yes" ]; then
        echo "Writing \"/etc/profile.d/tapa.sh\"..."
      fi
      quoted_home=$(shell_quote "$TAPA_INSTALL_DIR")
      printf 'export TAPA_HOME=%s\n' "$quoted_home" >/etc/profile.d/tapa.sh
      chmod 644 /etc/profile.d/tapa.sh
    fi
  fi
}

shell_quote() {
  printf "'"
  printf '%s' "$1" | sed "s/'/'\\\\''/g"
  printf "'"
}

modify_profile_path_in_file() {
  profile_file="$1"

  # Check if the profile file exists.
  if [ ! -f "$profile_file" ]; then
    if [ "$VERBOSE" = "yes" ]; then
      echo "The profile file \"$profile_file\" does not exist. Skipping..."
    fi
    return
  fi

  # Each line is checked on its own: an upgrade over an install that
  # predates TAPA_HOME already has the PATH line, and skipping the whole
  # file on that basis would leave TAPA_HOME unset for exactly the users
  # the variable was added for. -F because an install dir is a path, not a
  # regular expression.
  quoted_bin=$(shell_quote "$TAPA_INSTALL_DIR/usr/bin")
  quoted_home=$(shell_quote "$TAPA_INSTALL_DIR")
  path_line="export PATH=\"\$PATH\":$quoted_bin"
  home_line="export TAPA_HOME=$quoted_home"
  added=no

  for line in "$path_line" "$home_line"; do
    if grep -qF "$line" "$profile_file"; then
      continue
    fi
    if [ "$added" = "no" ] && [ "$QUIET" = "no" ]; then
      echo "Adding TAPA to \"$profile_file\"..."
    fi
    echo "$line" >>"$profile_file"
    added=yes
  done

  if [ "$added" = "no" ] && [ "$VERBOSE" = "yes" ]; then
    echo "TAPA is already set up in \"$profile_file\". Skipping..."
  fi
}

# Modify the PATH environment variable.
modify_profile_path() {
  if [ "$MODIFY_PROFILE_PATH" = "yes" ]; then
    if [ "$VERBOSE" = "yes" ]; then
      echo "Modifying the PATH environment variable..."
    fi

    # Modify the PATH environment variable in the user's profile files.
    modify_profile_path_in_file "$HOME/.profile"
    modify_profile_path_in_file "$HOME/.bashrc"
    modify_profile_path_in_file "$HOME/.bash_profile"
    modify_profile_path_in_file "$HOME/.zshrc"
    modify_profile_path_in_file "$HOME/.zprofile"

    if [ "$QUIET" = "no" ]; then
      echo "Please restart your shell to finish the installation."
      echo "Alternatively, you can run the following command to apply the changes:"
      echo "  export PATH=\"\$PATH:$TAPA_INSTALL_DIR/usr/bin\""
    fi
  fi
}

main "$@"
