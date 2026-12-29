# Fix a failed build

Find the step that failed, why, and run it again.

1. Why: `[diagnose_build]` gives the step, the likely cause and fix, the failed tests and the last lines of the log.
2. Not enough? Read that step's log: `[get_build_logs]` with the step's name, or search it for a word from the error.
3. Fix the code or the pipeline file, push, and build again. Check a changed pipeline file first: `[validate_pipeline_file]`.
4. The same commit again, after a problem outside the code: `[rerun_build]`. Only one step, such as a store upload: `[retry_step]`.

A build that does not start: `[get_build]` shows its place in the queue and what holds it. Often no runner is online or none fits, see `[list_runners]`, or a person has to approve it in Oore.

Do not run an unchanged build more than once more. It fails the same way.
