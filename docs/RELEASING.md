# Releases

Push a tag starting with `v`. `.github/workflows/release.yml` then runs the tests,
builds Builder for Linux (x86-64), macOS (Apple silicon) and Windows (x86-64),
publishes the archives with checksums as a GitHub release, and pushes the gateway
image to `ghcr.io/j-reed700/builder-gateway`.

Starting the workflow by hand does the same, except that the archives are attached to
the run and no release is created.
