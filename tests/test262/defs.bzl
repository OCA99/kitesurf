"""Shard the pinned Test262 archive independently of the Boa build."""

def _impl(ctx):
    python = ctx.attr._python[platform_common.ToolchainInfo].py3_runtime
    driver = ctx.file._driver
    config = ctx.file._config
    runner = ctx.executable._runner
    shared = ctx.actions.declare_file(ctx.label.name + "/shared.zip")
    shards = [ctx.actions.declare_file("%s/%d.zip" % (ctx.label.name, i)) for i in range(ctx.attr.shards)]
    ctx.actions.run(
        executable = python.interpreter,
        inputs = depset([driver, config, ctx.file._archive], transitive = [python.files]),
        arguments = ["-I", driver.path, "split", config.path, ctx.file._archive.path, shared.path] + [s.path for s in shards],
        outputs = [shared] + shards,
        mnemonic = "Test262Split",
        progress_message = "Partitioning Test262 into %d shards" % len(shards),
        toolchain = None,
    )

    reports = []
    for i, shard in enumerate(shards):
        out = ctx.actions.declare_file("%s/%d.json" % (ctx.label.name, i))
        ctx.actions.run(
            executable = python.interpreter,
            inputs = depset([driver, config, runner, shared, shard], transitive = [python.files]),
            arguments = ["-I", driver.path, "run", config.path, runner.path, shared.path, shard.path, out.path],
            outputs = [out],
            mnemonic = "Test262Run",
            progress_message = "Test262 shard %d/%d" % (i + 1, len(shards)),
            toolchain = None,
        )
        reports.append(out)
    return [DefaultInfo(files = depset(reports))]

test262_results = rule(
    implementation = _impl,
    attrs = {
        "shards": attr.int(mandatory = True),
        "_driver": attr.label(default = ":test262.py", allow_single_file = True),
        "_archive": attr.label(default = "@test262//file", allow_single_file = True),
        "_config": attr.label(default = "@boa_tester//:boa/test262_config.toml", allow_single_file = True),
        "_runner": attr.label(default = "//bazel/rust:boa_tester", executable = True, cfg = "exec"),
        "_python": attr.label(default = "@rules_python//python:current_py_toolchain", cfg = "exec"),
    },
)
