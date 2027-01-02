# Oore brand

The settled identity for Oore. It applies to the web app, the site, the docs,
the README, and anything else that carries the name. Decided in
[#1098](https://github.com/oore-ci/oore.build/issues/1098).

## Logo

The name is the logo. The word is `oore`, and its two o's are the mark: an open
ring for the source and a solid disc for the build that came out of it.

| File                                                               | Use                                                         |
| ------------------------------------------------------------------ | ----------------------------------------------------------- |
| `wordmark.svg`, `wordmark-dark.svg`                                | The logo. Use it wherever there is room for the word.       |
| `mark.svg`                                                         | The two o's alone, where the word does not fit.             |
| `logo.svg`                                                         | Favicon. Follows the browser's light or dark scheme.        |
| `favicon.ico`, `logo192.png`, `logo512.png`, `logo-avatar-192.png` | Icons on an ink tile, for places that need a filled square. |
| `og-image.png`                                                     | Social card.                                                |

In product code, draw the wordmark inline so it takes the text color
(`Wordmark` in `oore-ci/oore-web/src/shell`).

- The logo is ink on a light ground or near-white on a dark ground. It is never
  tinted.
- Keep clear space of one o around it.
- Do not put another symbol next to the wordmark, and do not set the name in a
  font next to the mark.
- The wordmark is drawn, not typed. Do not rebuild it from a font.

## Color

Oore has no brand hue. Color appears only to report state.

| Role                               | Light     | Dark      |
| ---------------------------------- | --------- | --------- |
| Ground                             | `#FFFFFF` | `#121212` |
| Ink (text, primary buttons, links) | `#171717` | `#F2F2F2` |
| Muted text                         | `#6B6B6B` | `#A3A3A3` |
| Line                               | `#E5E5E5` | `#2A2A2A` |
| Failed                             | `#C4281C` | `#FF7A6B` |
| Needs you                          | `#9A5B00` | `#F0B14A` |

The product tokens live in `oore-ci/oore-web/src/kit/kit.css`. Red and amber never
decorate; they mean failed and needs you.

## Type

- DM Sans for interface and marketing text.
- JetBrains Mono for commands, logs, hashes, and other machine data.

## Name

- The product is Oore. Capital O in sentences.
- Commands are lowercase and backticked in prose: `oore`, `oored`, `oore runner`, `oore-web`.
- The line next to the name: Mobile CI on your own machines.

## Voice

- Plain. Words a new teammate knows. No slogans and no exclamation marks.
- Concrete. A number, a file, or a command instead of an adjective.
- Yours. Your machines, your keys, your builds. Oore is the tool, never the hero.
- Honest. Say what failed and what to do next. Say alpha when it is alpha.

<!-- copy-check:ignore-start -->

| Write                                                        | Not                             |
| ------------------------------------------------------------ | ------------------------------- |
| Your Mac mini is a mobile CI server.                         | Supercharge your mobile DevOps. |
| Signing certificate expired on 3 December. Upload a new one. | Oops! Something went wrong.     |
| Start build                                                  | Kick off a new pipeline run now |

<!-- copy-check:ignore-end -->

## Terminology

Use one term per concept across docs, CLI help, errors, and guides.

| Concept                 | Use                             | Avoid                                | Notes                                                                                                             |
| ----------------------- | ------------------------------- | ------------------------------------ | ----------------------------------------------------------------------------------------------------------------- |
| Mobile codebase in Oore | `app`                           | `project`                            | Keep `project_id` as an API identifier; external terms like "Flutter project" or "Google Cloud project" are fine. |
| The `oored` process     | `daemon`                        | `server`, `backend`                  | Use `control plane` only when contrasting install roles, and `instance` for a deployed installation.              |
| The browser interface   | `web UI`                        | `web app`, `frontend`                | Avoids overloading `app`.                                                                                         |
| Build executor          | `runner`                        | `builder`, `agent`, `worker`         | Use `oore runner` for the command, not `oore-runner`.                                                             |
| Pipeline configuration  | `pipeline file` or `.oore.yaml` | `Oore file`                          |                                                                                                                   |
| Auth modes              | `Local mode`, `Remote mode`     | `Local Only`, `External Access`      | Keep legacy API/enum values backward compatible; use canonical names in prose.                                    |
| OAuth / MCP caller      | `client` or `chat client`       | `app`                                | Avoids colliding with Oore apps.                                                                                  |
| Product name            | `Oore`                          | `Oore CI`, lowercase `oore` in prose | Lowercase only for CLI commands in backticks.                                                                     |

## Writing mechanics

- **US English** everywhere (`behavior`, `canceled`, `color`, `licenses`, `recognize`, `anymore`).
- **Oxford comma** in lists of three or more items.
- **No contractions** (`do not`, `cannot`) and **no exclamation marks** in user-facing copy.
- **Capitalize `ID`** in prose (`app ID`, `build ID`, `bundle ID`, `request ID`).
- **Backtick code tokens**: commands, flags, env vars, paths, filenames, and ability names.
- **Sentence case** for headings, labels, and UI paths (`**Settings > Notifications > Add**`).

| Surface                                  | Casing                     | Trailing period                          |
| ---------------------------------------- | -------------------------- | ---------------------------------------- |
| Docs and guide headings                  | Sentence case              | No                                       |
| CLI command `about` (one sentence)       | Sentence case, imperative  | No                                       |
| CLI flag `help` / multi-sentence `about` | Sentence case              | Yes                                      |
| CLI `Error:` body                        | Lowercase start            | No                                       |
| CLI `Hint:` / API `hint`                 | Sentence case, actionable  | Yes                                      |
| API `error.message`                      | Sentence case              | No (one sentence) / Yes (multi-sentence) |
| Runner `[oore-*]` logs                   | Sentence case after prefix | No                                       |
