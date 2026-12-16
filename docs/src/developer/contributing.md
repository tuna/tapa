# Contributing to TAPA

## Pull Request Process

1. Fork the TAPA repository and create a new branch for your feature or bug fix.
2. Make small, atomic commits with Conventional subjects (for example,
   `fix(tapa-ir): reject invalid stream depths`). Include the required
   `Co-Authored-By: Kimi K3.1 Pro <noreply@moonshot.ai>` trailer in every
   commit.
3. Ensure all tests pass and pre-commit hooks run successfully.
4. Write a clear and concise description of your changes in the pull request.
5. Request a review from the TAPA maintainers.

### Continuous Integration

TAPA uses GitHub Actions for continuous integration:

1. Development-branch pushes run pre-commit, Bazel tests, the documentation
   build, and the public-API audit. A branch whose name ends in `/next` is
   fast-forwarded into `main` once all four pass.
2. Pushes to `main` build a release artifact and run the staging test matrix
   across supported operating systems and Vitis versions.
3. Release builds package the binary distribution on self-hosted runners.
4. A nightly job builds the regression designs, checks that the links in
   `README.md` and `docs/src/` are live, and bumps `VERSION`.

### Documentation

- Update the documentation in the `docs/src/` directory for any new features
  or changes, in the same commit as the code (see `AGENTS.md`).
- To preview changes or build the HTML site, use the mdBook targets in
  [Building from Source — Build the
  Documentation](build.md#build-the-documentation); Bazel fetches mdBook, so
  nothing needs to be installed first.

### Testing

- Land a bug fix with the test that would have caught it. Commit a new test
  only when it protects a contract no existing test owns (see `AGENTS.md`).
- Ensure all existing tests pass before submitting your changes.
- Run the full test suite using the following command:

  ```bash
  bazel test //...
  ```

- When changing the task-graph schema, check both the JSON producer in
  `tapacc/frontend/program_builder.cpp` and the strict `tapa-ir` parser.
  The Linux-only conformance test runs `tapa analyze` on the vector-add
  example and three functional kernels. It parses the unmodified `tapacc`
  output, checks template names and ignored task boundaries, and verifies
  that the rewritten sources retain the production TAPA include.

  ```bash
  bazel test //tapa-core:tapacc_conformance_test  # Linux only
  ```

## Reporting Issues

- Use the GitHub issue tracker to report bugs or suggest new features.
- Provide a clear and concise description of the issue or feature request.
- Include steps to reproduce the issue, if applicable.
- Attach relevant log files or screenshots, if available.

## Community Guidelines

- Be respectful and considerate in all interactions with other contributors.
- Provide constructive feedback on pull requests and issues.
