"""Build the native release archive with the same profile as Cargo's dist."""

load("@screenie_metadata//:defs.bzl", "VERSION")

_DIST = {
    "//command_line_option:compilation_mode": "opt",
    "@rules_rust//rust/settings:codegen_units": 1,
    "@rules_rust//rust/settings:lto": "thin",
}

def _dist_profile_impl(_settings, _attr):
    return _DIST

_dist_profile = transition(
    implementation = _dist_profile_impl,
    inputs = [],
    outputs = _DIST.keys(),
)

def _release_archive_impl(ctx):
    name = "screenie-%s-%s-unknown-linux-gnu.tar.gz" % (VERSION, ctx.attr.arch)
    archive = ctx.actions.declare_file("dist/" + name)
    checksum = ctx.actions.declare_file("dist/" + name + ".sha256")

    # Generate the man pages and completions with the exact binary being shipped.
    args = ctx.actions.args()
    args.add(ctx.file.binary)
    args.add(ctx.info_file)
    args.add(archive)
    args.add_all(ctx.files.docs)
    ctx.actions.run(
        executable = ctx.executable._packager,
        arguments = [args],
        inputs = [ctx.file.binary, ctx.info_file] + ctx.files.docs,
        outputs = [archive, checksum],
        mnemonic = "ScreenieArchive",
        progress_message = "Packaging " + name,
    )
    return [DefaultInfo(files = depset([archive, checksum]))]

release_archive = rule(
    implementation = _release_archive_impl,
    attrs = {
        "arch": attr.string(mandatory = True),
        "binary": attr.label(mandatory = True, allow_single_file = True, cfg = _dist_profile),
        "docs": attr.label_list(allow_files = True),
        "_packager": attr.label(default = "//tools:dist", cfg = "exec", executable = True),
        "_allowlist_function_transition": attr.label(
            default = "@bazel_tools//tools/allowlists/function_transition_allowlist",
        ),
    },
)
