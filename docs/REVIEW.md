# Code review

```text
/review                          your uncommitted changes
/review 37                       pull request 37 (also #37 or its URL)
/review feature/picker           a branch, tag or commit
/review --panel [TARGET]         choose several models to review in turn
/review --models A,B [TARGET]    the same, by name
/review --current [TARGET]       use the current model, in this session
/review lesson "TEXT"            add a check for this project
```

Pull requests and branches are checked out in a temporary worktree, so your own
checkout isn't touched. A review never edits files. Commands still need your
approval as usual.

## Who reviews

`/review` uses the models in `review_panel` if you set it, otherwise the `reviewer`
role, otherwise the current model:

```toml
review_panel = ["claude/claude-sonnet-5-5", "local/qwen3:8b"]
```

You can also set it with `/routing panel A,B`. Panel models run one after another,
each in a new session, so none sees the conversation or another's review. At the
end you get their findings side by side, with the ones two or more models agree on.
`Ctrl+C` stops the panel and compares the reviews that finished.

## What is checked

- built-in checks, such as unused commands, swallowed errors, weak tests and
  outdated docs
- your project's checks from `.builder/review.md`: every bullet, up to 40
- new commands, options, settings and public functions in the change, to see that
  they are used and tested

The model has to answer every check and back each finding with output from a tool it
ran. A separate request then checks that the output supports the finding. If it
doesn't, the model gets two chances to correct the report. After that, the finding is
marked `UNCONFIRMED`. Checks that were skipped are marked `NOT CHECKED`.

Your own checks are read from your checkout, never from the pull request.
