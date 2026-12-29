# Run Oore in Docker

One command starts the server and an Android builder on Linux, or anywhere Docker runs.

1. Start it:

   ```sh
   curl -fsSLO https://oore.build/compose.yaml
   docker compose up -d
   docker compose exec oore link
   ```

   The last line prints the link to set up Oore. Later it prints a link to sign in.

2. Choose who signs in. **Only me, on this computer** is ready at once. For a team, give the server a domain first (step 4).
3. Add the first app: see the add-app guide. The Android builder joins by itself. Its first build takes longer, since it fetches Flutter and the Android SDK.
4. Reach it from other computers: point a domain at the machine, put `OORE_DOMAIN=ci.example.com` and `COMPOSE_PROFILES=https` in a file named `.env` beside `compose.yaml`, then `docker compose up -d`. The certificate comes by itself.
5. iOS needs a Mac, because Apple's tools run nowhere else. In the web app open **Settings > Runners > Add runner** and run its two commands in Terminal on the Mac. The Mac must reach the server's address.

Update: `docker compose pull && docker compose up -d`. Back up the `data` volume: it holds the database, its encryption key and the builds. On a computer with an Arm chip the Android builder runs emulated and is slow. See the runners: `[list_runners]`.
