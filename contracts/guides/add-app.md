# Add an app

Add a repository as an app, with a pipeline for each Oore file in it.

Adding an app trusts its repository: its commands run on your runner. Only an owner or admin can do it.

1. Find the repository: `[list_source_repositories]` lists the connected ones with their IDs. If it is missing, open its source under **Settings > Sources** and select **Sync repositories**.
2. Add it: `[create_project]` with `name` and `repository_id`. For a Git folder on the Oore Mac, give `local_repository_path` instead, as an absolute path. That works only on an Oore without external access.
3. Oore reads the default branch and adds a pipeline for each `.oore.yaml` it finds. For a file added later to a folder on the Mac, use `[refresh_repository_config_files]`; pushed ones are found by themselves.
4. No Oore file yet? Run `oore init` in the repository, commit and push.
5. A pipeline for a file with another name: `[create_pipeline]` with `name` and `config_path`, such as `.oore/release.yaml`.

In the web app: **Apps > Add**. Developers and testers see an app only after they are added to it, see the people guide.
