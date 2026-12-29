# Add an app

Add a repository as an app, with a pipeline for each Oore file in it.

Adding an app trusts its repository: its commands run on your runner. Only an owner or admin can do it.

In a terminal, in a clone of the repository: `oore app add`. Elsewhere: `oore app add zerodha/kite`, or the path of a Git folder on the Oore Mac. A folder works only on an Oore without external access.

Over the API or MCP:

1. Find the repository's ID: `[list_source_repositories]`. If it is missing, open its source under **Settings > Git sources** and select **Sync repositories**.
2. Add it: `[create_project]` with `name` and `repository_id`, or `local_repository_path` for a folder.
3. Oore reads the default branch and adds a pipeline for each `.oore.yaml` it finds. A file pushed later is found when the Git host can reach Oore. Otherwise, and for a folder on the Mac, use `[refresh_repository_config_files]`, or run `oore app add` again.
4. No Oore file yet? Run `oore init` in the repository, commit and push.
5. A pipeline for a file with another name: `[create_pipeline]` with `name` and `config_path`, such as `.oore/release.yaml`.

In the web app: **Apps > Add**. Developers and testers see an app only after they are added to it, see the people guide.
