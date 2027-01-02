# Release to users

Move a build through its store tracks, widen the rollout, or stop it.

1. A build with `publish` in its pipeline file makes a release when its upload succeeds. See them: `[list_releases]`, and one with its history: `oore release show`.
2. Write what is new before the upload: `[set_release_notes]`.
3. Move it to another track, such as internal to production: `[promote_build]`.
4. Widen a staged rollout: `[update_rollout]`. Finish it: `[complete_release]`.
5. An App Store version that Apple approved and that waits for you: `[release_now]`.
6. Something is wrong: `[pause_release]` or `[halt_release]`. Phones that already updated keep the version, so ship a fix with a higher version code.
7. The store refused it: the release says why. Fix that, then `[retry_release]`.

Hold every release for a while: `oore release freeze set --app Kite --reason "Sale weekend"`. Builds and tester installs go on; uploads wait.

Check before the upload what the store would refuse: `[get_store_readiness]`. Crash rates and ratings: `[get_store_vitals]`.

A token needs the ability `release_operate` to pause, halt, and retry, and `release_manage` for the rest.
