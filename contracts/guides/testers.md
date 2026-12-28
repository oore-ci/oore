# Give a build to testers

Send an install link, share with a tester group, or use a store's test track.

- **One phone, now:** `[get_install_link]` makes a link that opens an install page. Android needs an `.apk`, not an `.aab`. iOS needs an Ad Hoc `.ipa` with the phone in its profile, and an HTTPS address.
- **A group:** make it once with `oore tester group create --name QA --member dana@example.com`, then send it any build: `[share_build_with_testers]`. The members must have an account, see the people guide. See the groups: `[list_tester_groups]`.
- **Google Play's internal track or TestFlight:** put `publish` in the pipeline file, see store-google-play and store-app-store. Every successful build then goes there by itself.

A tester opens Oore on the phone and sees the latest build of each app they were added to. What they write back: `[list_recent_feedback]`. Who installed a build: `[list_build_installs]`.
