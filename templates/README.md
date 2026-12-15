# sy Ignore Templates

> [!NOTE]
> This directory and the `--exclude-template` / `.syignore` support it
> describes belong to the 0.6.x engine on `main`. The `rewrite/clean-slate`
> branch does not load ignore files or templates yet.

This directory contains example ignore templates for common project types.

## Usage

### Option 1: Copy to your config directory

Templates are loaded from `<config-dir>/sy/templates/` (`~/.config/sy/templates`
on Linux, or `~/Library/Application Support/sy/templates` on macOS):

```bash
# Create templates directory (Linux example)
mkdir -p ~/.config/sy/templates

# Copy templates you want
cp templates/*.syignore ~/.config/sy/templates/

# Use with --exclude-template flag
sy /source /dest --exclude-template rust
sy /source /dest --exclude-template node --exclude-template python
```

### Option 2: Use .syignore files in your project

Create a `.syignore` file in your project root (similar to `.gitignore`):

```bash
# Create .syignore
cat > /path/to/project/.syignore <<'EOF'
# Project-specific ignore patterns
target/
node_modules/
__pycache__/
EOF

# sy automatically loads .syignore from a local source directory
sy /path/to/project /backup
```

## Available Templates

- **rust.syignore** - For Rust projects (`target/`, `Cargo.lock`, etc.)
- **node.syignore** - For Node.js projects (`node_modules/`, `dist/`, logs, etc.)
- **python.syignore** - For Python projects (`__pycache__/`, `.venv/`, `dist/`, etc.)

## Pattern Syntax

Templates use rsync-style filter syntax:

```
# Comments start with # on their own line
*.log
# Exclude target directory and all contents
target/
# Explicit include (+ prefix)
+ *.txt
# Explicit exclude (- prefix is optional; exclude is default)
- *.tmp
```

## Priority Order

When multiple filter sources are used, rules are evaluated in this order (first match wins):

1. `--filter` CLI flags (highest priority)
2. `--include`, `--exclude`, `--include-from`, and `--exclude-from` CLI flags
3. `--exclude-template` templates
4. `.syignore` file in a local source directory
5. `.gitignore` rules when `--gitignore` is enabled (lowest priority)

## Creating Custom Templates

Create your own templates in your config templates directory:

```bash
# Create a custom template (Linux example)
cat > ~/.config/sy/templates/myproject.syignore <<'EOF'
# Custom ignore patterns for my project
build/
cache/
*.tmp
EOF

# Use it
sy /source /dest --exclude-template myproject
```

## Examples

```bash
# Rust project backup
sy ~/rust-project ~/backups/rust --exclude-template rust

# Node.js project with custom .syignore
cd ~/node-app
echo "node_modules/" > .syignore
echo "dist/" >> .syignore
sy . ~/backups/node-app

# Multiple templates
sy ~/monorepo ~/backups --exclude-template rust --exclude-template node

# Combine with CLI patterns
sy ~/project ~/backup --exclude-template rust --exclude "*.bak"
```
