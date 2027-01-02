#!/usr/bin/env bash
# Makes the Google key that Oore asks for: one service account with a JSON
# file, which publishes to Google Play and reads crashes from Firebase.
#
# Meant for Google Cloud Shell, where gcloud is signed in already:
#   curl -fsSL https://oore.build/google-key | bash
#
# Without questions:
#   ... | bash -s -- --project my-project --firebase app-one,app-two
set -euo pipefail

ACCOUNT_NAME="oore-ci"
APIS=(
  iam.googleapis.com
  androidpublisher.googleapis.com
  playdeveloperreporting.googleapis.com
  firebasecrashlytics.googleapis.com
)
CRASH_ROLE="roles/firebasecrashlytics.viewer"
PLAY_USERS="https://play.google.com/console/users-and-permissions"

PROJECT=""
FIREBASE=""
FIREBASE_GIVEN=0
KEY_FILE=""

say() { printf '%s\n' "$*"; }
step() { printf '\n%s\n' "$*"; }
fail() {
  printf '\n%s\n' "$*" >&2
  exit 1
}

usage() {
  say 'Usage: google-key [--project ID] [--firebase ID,ID] [--out FILE]'
  say ''
  say '  --project   The Google Cloud project that holds the service account.'
  say '  --firebase  Firebase projects whose crashes Oore reads. "" for none.'
  say '  --out       Where the key is saved.'
}

# The script itself arrives on stdin, so answers come from the terminal.
has_terminal() { { : </dev/tty; } 2>/dev/null; }
ask() {
  local answer=""
  printf '%s' "$1" >/dev/tty
  IFS= read -r answer </dev/tty || true
  printf '%s' "$answer"
}

parse_args() {
  while [[ $# -gt 0 ]]; do
    case "$1" in
      --project | --firebase | --out)
        [[ $# -ge 2 ]] || fail "$1 needs a value."
        case "$1" in
          --project) PROJECT="$2" ;;
          --firebase) FIREBASE="$2" FIREBASE_GIVEN=1 ;;
          --out) KEY_FILE="$2" ;;
        esac
        shift 2
        ;;
      -h | --help)
        usage
        exit 0
        ;;
      *) fail "Unknown option: $1" ;;
    esac
  done
}

require_gcloud() {
  command -v gcloud >/dev/null 2>&1 ||
    fail 'gcloud is not installed here. Run this in Google Cloud Shell: https://shell.cloud.google.com'
  [[ -n "$(gcloud auth list --filter=status:ACTIVE --format='value(account)' 2>/dev/null)" ]] ||
    fail 'gcloud is not signed in. Run: gcloud auth login'
}

# Turns "1 3" or "my-project" into project IDs, one a line. The list it picks
# from is in the remaining arguments.
picked() {
  local answer="$1" word
  shift
  for word in ${answer//,/ }; do
    if [[ "$word" =~ ^[0-9]+$ ]]; then
      ((10#$word >= 1 && 10#$word <= $#)) || return 1
      printf '%s\n' "${!word}"
    else
      printf '%s\n' "$word"
    fi
  done
}

show_list() {
  local index=0 id
  for id in "$@"; do
    index=$((index + 1))
    printf '  %2d  %s\n' "$index" "$id"
  done
}

read_projects() { # filter
  gcloud projects list --filter="$1" --format='value(projectId)' --sort-by=projectId
}

choose_project() {
  [[ -z "$PROJECT" ]] || return 0
  has_terminal || fail 'Specify a project to use: --project ID'
  local listed ids=() id answer
  listed="$(read_projects 'lifecycleState:ACTIVE')" ||
    fail 'Google did not list your projects. See the error above.'
  while IFS= read -r id; do
    # Projects that Apps Script makes are not meant for this.
    [[ -z "$id" || "$id" == sys-* ]] || ids+=("$id")
  done <<<"$listed"
  ((${#ids[@]} > 0)) ||
    fail 'You have no Google Cloud project yet. Create one, then run this again: https://console.cloud.google.com/projectcreate'
  step 'Which project should hold the service account? Any one works, for all your apps.'
  show_list "${ids[@]}"
  while [[ -z "$PROJECT" ]]; do
    answer="$(ask 'Number or project ID: ')"
    [[ -n "$answer" ]] || fail 'No project was chosen. Nothing was changed.'
    PROJECT="$(picked "$answer" "${ids[@]}")" || PROJECT=""
    [[ "$PROJECT" != *$'\n'* ]] || PROJECT=""
    [[ -n "$PROJECT" ]] || say 'Pick one from the list.'
  done
}

choose_firebase() {
  ((FIREBASE_GIVEN == 0)) || return 0
  has_terminal || return 0
  local listed ids=() id answer
  # Firebase puts this label on every project it is added to.
  listed="$(read_projects 'lifecycleState:ACTIVE AND labels.firebase:enabled')" || listed=""
  while IFS= read -r id; do
    [[ -z "$id" ]] || ids+=("$id")
  done <<<"$listed"
  step 'Which Firebase projects should Oore read crashes from?'
  ((${#ids[@]} == 0)) || show_list "${ids[@]}"
  while true; do
    answer="$(ask 'Numbers or project IDs, or Enter for none: ')"
    if FIREBASE="$(picked "$answer" ${ids[@]+"${ids[@]}"})"; then break; fi
    say 'Pick from the list.'
  done
}

turn_on_apis() {
  step "Enabling the Google Play and Crashlytics APIs in $PROJECT..."
  gcloud services enable "${APIS[@]}" --project="$PROJECT" --quiet ||
    fail "The APIs could not be enabled. You need the Owner or Editor role in $PROJECT."
}

make_account() {
  EMAIL="$ACCOUNT_NAME@$PROJECT.iam.gserviceaccount.com"
  # Projects that belong to a domain are named "example.com:project".
  if [[ "$PROJECT" == *:* ]]; then
    EMAIL="$ACCOUNT_NAME@${PROJECT#*:}.${PROJECT%%:*}.iam.gserviceaccount.com"
  fi
  if gcloud iam service-accounts describe "$EMAIL" --project="$PROJECT" >/dev/null 2>&1; then
    step "Using the service account $EMAIL"
    return 0
  fi
  step "Creating the service account $EMAIL..."
  gcloud iam service-accounts create "$ACCOUNT_NAME" --project="$PROJECT" \
    --display-name='Oore' --description='Publishes builds and reads crashes for Oore' --quiet ||
    fail "The service account could not be created. You need the Service Account Admin role in $PROJECT."
}

# A new account takes a few seconds until other projects know it.
grant_crashes() { # firebase project
  local delay error=""
  for delay in 0 3 6 12; do
    sleep "$delay"
    if error="$(gcloud projects add-iam-policy-binding "$1" \
      --member="serviceAccount:$EMAIL" --role="$CRASH_ROLE" \
      --condition=None --quiet 2>&1 >/dev/null)"; then
      return 0
    fi
    [[ "$error" == *'does not exist'* ]] || break
  done
  printf '%s\n' "$error" >&2
  return 1
}

grant_firebase() {
  local id
  MISSED=()
  for id in ${FIREBASE//,/ }; do
    step "Granting Crashlytics read access in $id..."
    grant_crashes "$id" || MISSED+=("$id")
  done
}

make_key() {
  local error=""
  if [[ -z "$KEY_FILE" ]]; then
    KEY_FILE="$HOME/oore-google-key-$(date +%Y%m%d-%H%M%S).json"
  fi
  [[ ! -e "$KEY_FILE" ]] || fail "$KEY_FILE already exists. Pick another name with --out."
  step 'Creating the key...'
  umask 077
  if error="$(gcloud iam service-accounts keys create "$KEY_FILE" \
    --iam-account="$EMAIL" --project="$PROJECT" --quiet 2>&1)"; then
    return 0
  fi
  printf '%s\n' "$error" >&2
  case "$error" in
    *isableServiceAccountKeyCreation* | *'Key creation is not allowed'*)
      say '' >&2
      say 'Your Google Cloud organization does not allow keys for service accounts.' >&2
      say 'Options:' >&2
      say "  - Ask an Organization Policy Administrator to disable" >&2
      say "    iam.disableServiceAccountKeyCreation for the project $PROJECT," >&2
      say '    then run this again.' >&2
      say '  - Run this again and pick a project outside the organization.' >&2
      exit 1
      ;;
    *) fail "The key could not be created. An account holds ten keys at most: https://console.cloud.google.com/iam-admin/serviceaccounts?project=$PROJECT" ;;
  esac
}

finish() {
  local id
  step 'Done.'
  say "  Account  $EMAIL"
  say "  Key      $KEY_FILE"
  if ((${#MISSED[@]} > 0)); then
    say ''
    say 'It cannot read crashes in these projects yet. Ask an owner of each to run:'
    for id in "${MISSED[@]}"; do
      say "  gcloud projects add-iam-policy-binding $id --member=serviceAccount:$EMAIL --role=$CRASH_ROLE --condition=None"
    done
  fi
  say ''
  say 'Next steps:'
  say "  1. Google Play: invite the account as a user at $PLAY_USERS"
  say '     with these permissions: View app information, Release apps to testing tracks,'
  say '     Release to production.'
  say '  2. Oore: choose the file where it asks for the Google key.'
  say "  3. Then delete this copy: rm '$KEY_FILE'"
  # Cloud Shell hands the file to the browser.
  if command -v cloudshell >/dev/null 2>&1; then
    say ''
    say 'Your browser should prompt you to download the key now.'
    cloudshell download "$KEY_FILE" || say 'Automatic download failed. Use the ⋮ menu, then Download.'
  fi
}

# Called on the last line, so that a script cut short runs nothing.
main() {
  parse_args "$@"
  require_gcloud
  choose_project
  choose_firebase
  turn_on_apis
  make_account
  grant_firebase
  make_key
  finish
}

main "$@"
