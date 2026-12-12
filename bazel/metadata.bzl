"""Expose the workspace metadata used by Rust and the release archive."""

load("@toml2json//toml:defs.bzl", "toml")

def _workspace_metadata_impl(ctx):
    ctx.watch(ctx.attr.manifest)
    package = toml.decode_file(ctx, ctx.path(ctx.attr.manifest))["workspace"]["package"]
    ctx.file("BUILD.bazel", "")
    ctx.file("defs.bzl", "VERSION = %r\nREPOSITORY = %r\n" % (package["version"], package["repository"]))
    return ctx.repo_metadata(reproducible = True)

workspace_metadata = repository_rule(
    implementation = _workspace_metadata_impl,
    attrs = {"manifest": attr.label(mandatory = True)},
)
