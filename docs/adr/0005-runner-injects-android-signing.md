# 0005: The runner injects Android signing into Gradle

Status: accepted, October 2026 (#822)

## Decision

The runner passes the pipeline's keystore to Gradle through the Android Gradle
plugin's `android.injected.signing.*` properties. `android-sign` checks
every Android file and re-signs any that Gradle did not sign with that key.

## Why

Apps need no committed keys and no Oore-specific Gradle code.

## Consequences

The injected properties override the app's signing config. An app's Gradle files
must still configure in CI, where its local key files are missing.
