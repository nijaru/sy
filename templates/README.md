# Ignore patterns for project copies

Start with [Rust](rust.syignore), [Node.js](node.syignore) or
[Python](python.syignore). Review the patterns before using them for backups:
they skip more than build output, including editor settings and, for Node.js,
some environment files.

From the sy checkout, preview a copy without changing the source project:

```sh
sy -anv --exclude-from templates/rust.syignore ~/project/ ~/backup/project
```

Repeat `--exclude-from` to combine files. The first matching rule wins, so put
exceptions first. For example, to keep `dist/` in a Node.js copy:

```sh
sy -anv --include 'dist/' --exclude-from templates/node.syignore ~/app/ ~/backup/app
```

Remove `-n` to copy. For rules that travel with the project, merge the patterns
into `.syignore` at the source root instead. sy does not load nested ignore
files. The root `.syignore` itself is copied unless excluded.

Excluded destination entries survive `--delete` unless you also pass
`--delete-excluded`. See [filters and ignore files](../README.md#filters-and-ignore-files)
for pattern syntax and precedence.
