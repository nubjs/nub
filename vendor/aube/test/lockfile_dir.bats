#!/usr/bin/env bats
#
# `lockfileDir`: keep the lockfile in a different directory than the
# project root, with the project recorded under the lockfile's
# `importers:` map keyed by its relative path. See
# [pnpm/test/install/misc.ts:112] for the canonical pnpm behavior this
# matches.

bats_require_minimum_version 1.5.0

setup() {
	load 'test_helper/common_setup'
	_common_setup
}

teardown() {
	_common_teardown
}

@test "lockfileDir: writes lockfile to the named dir, not the project root" {
	mkdir project
	cat >project/package.json <<'JSON'
{
  "name": "lfd-host",
  "version": "1.0.0",
  "dependencies": { "is-odd": "3.0.1" }
}
JSON

	cd project || return
	npm_config_lockfile_dir=.. run aube install --no-frozen-lockfile
	assert_success

	# Lockfile lives in the parent, not the project root.
	assert_file_exists ../nub.lock
	assert_file_not_exists nub.lock

	# node_modules and the linker output stay with the project.
	assert_file_exists node_modules/is-odd/index.js
}

@test "lockfileDir: importer key is the project's relative path" {
	mkdir project
	cat >project/package.json <<'JSON'
{
  "name": "lfd-importer-key",
  "version": "1.0.0",
  "dependencies": { "is-odd": "3.0.1" }
}
JSON

	cd project || return
	npm_config_lockfile_dir=.. run aube install --no-frozen-lockfile
	assert_success

	# Importer is keyed by `project` (the directory name), not `.`.
	# Match leading whitespace + `project:` to avoid matching the
	# package name embedded inside other lockfile fields.
	run grep -E "^[[:space:]]+project:" ../nub.lock
	assert_success
	run grep -E "^[[:space:]]+\.:" ../nub.lock
	assert_failure
}

@test "lockfileDir: creates the target directory if missing" {
	# pnpm parity: a missing folder is made rather than refused.
	mkdir project
	cat >project/package.json <<'JSON'
{
  "name": "lfd-mkdir",
  "version": "1.0.0",
  "dependencies": { "is-odd": "3.0.1" }
}
JSON

	cd project || return
	npm_config_lockfile_dir=../shared-locks/nested run aube install --no-frozen-lockfile
	assert_success

	assert_file_exists ../shared-locks/nested/nub.lock
	assert_file_not_exists nub.lock
}

@test "lockfileDir: refuses to write a lockfile already used by another project" {
	# Multi-project shared lockfiles outside a workspace are out of
	# scope here: silently overwriting the first project's importer
	# entries (and orphan-stripping its packages) would be data-
	# destructive.
	mkdir alpha beta
	cat >alpha/package.json <<'JSON'
{
  "name": "lfd-alpha",
  "version": "1.0.0",
  "dependencies": { "is-odd": "3.0.1" }
}
JSON
	cat >beta/package.json <<'JSON'
{
  "name": "lfd-beta",
  "version": "1.0.0",
  "dependencies": { "is-even": "1.0.0" }
}
JSON

	(cd alpha && npm_config_lockfile_dir=.. aube install --no-frozen-lockfile)
	assert_file_exists nub.lock

	cd beta || return
	npm_config_lockfile_dir=.. run aube install --no-frozen-lockfile
	assert_failure
	assert_output --partial "already records other"
	assert_output --partial "alpha"
}

@test "lockfileDir: refuses to clobber a parent dir that is itself a project" {
	# The directory is itself someone's project root (importer `.`).
	# Pointing a subdir there would silently drop the parent's entry on
	# write — same data-loss class as two unrelated peers.
	cat >package.json <<'JSON'
{
  "name": "lfd-parent",
  "version": "1.0.0",
  "dependencies": { "is-odd": "3.0.1" }
}
JSON
	mkdir child
	cat >child/package.json <<'JSON'
{
  "name": "lfd-child",
  "version": "1.0.0",
  "dependencies": { "is-even": "1.0.0" }
}
JSON

	aube install --no-frozen-lockfile
	assert_file_exists nub.lock

	cd child || return
	npm_config_lockfile_dir=.. run aube install --no-frozen-lockfile
	assert_failure
	assert_output --partial "already records other"
}

@test "lockfileDir: warm install reads the relocated lockfile" {
	# Round-trip: write once, wipe node_modules, install again. The
	# second install must read the relocated lockfile (not regenerate)
	# and the `importers:` block must still use `project`, not `.`.
	mkdir project
	cat >project/package.json <<'JSON'
{
  "name": "lfd-roundtrip",
  "version": "1.0.0",
  "dependencies": { "is-odd": "3.0.1" }
}
JSON

	cd project || return
	npm_config_lockfile_dir=.. run aube install --no-frozen-lockfile
	assert_success

	rm -rf node_modules

	npm_config_lockfile_dir=.. run aube install --frozen-lockfile
	assert_success
	assert_file_exists node_modules/is-odd/index.js

	run grep -E "^[[:space:]]+project:" ../nub.lock
	assert_success
}
