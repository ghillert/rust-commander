#!/usr/bin/env python3
"""Offline release rehearsal: versioning, branch/tag guards and resumable uploads."""
import base64
import copy
import json
from pathlib import Path
import sys
import tempfile
import unittest
import os
import platform
import re
import shutil
import subprocess
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
import release

MANIFEST = '[package]\nname = "rust-commander"\nversion = "0.7.0"\n\n[dependencies]\nfoo = "1"\n'
LOCK = 'version = 4\n\n[[package]]\nname = "foo"\nversion = "1.2.3"\nsource = "registry+example"\nchecksum = "abc"\n\n[[package]]\nname = "rust-commander"\nversion = "0.7.0"\ndependencies = ["foo"]\n'


class FakeGitHub:
    repo = "ghillert/rust-commander"
    prefix = "repos/ghillert/rust-commander/"

    def __init__(self):
        self.files = {"source": {"Cargo.toml": MANIFEST, "Cargo.lock": LOCK,
                                 release.TARGETS_FILE: json.dumps(release.TARGETS)}}
        self.branch = None
        self.tag = None
        self.commit = None
        self.release = None
        self.assets = []
        self.pull_requests = []
        self.run = {"path": ".github/workflows/release.yml", "event": "workflow_dispatch",
                    "head_branch": "main", "head_sha": "source", "status": "completed"}
        self.jobs = [{"name": name, "conclusion": "success"} for name in
                     ["Prepare verified release commit", *(f"Package {target}" for target in release.TARGETS)]]

    def file(self, name, ref, missing=False):
        return self.files[ref].get(name) if missing else self.files[ref][name]

    def get(self, path, missing=False):
        if path == "actions/runs/123":
            return self.run
        if path == "actions/runs/123/jobs?filter=latest&per_page=100&page=1":
            return {"jobs": self.jobs}
        if path.startswith("releases/tags/"):
            return self.release if self.release and not self.release.get("draft") else None
        if path.startswith("releases?"):
            return [dict(self.release, tag_name="v0.8.0")] if self.release else []
        if path.startswith("git/ref/heads/"):
            return {"object": {"sha": self.branch}} if self.branch else None
        if path.startswith("git/ref/tags/"):
            return {"object": {"sha": self.tag, "type": "commit"}} if self.tag else None
        if path.startswith("commits/"):
            return self.commit
        if "/assets?" in path:
            return copy.deepcopy(self.assets)
        if path.startswith("pulls?state=all&base=main&head="):
            return copy.deepcopy(self.pull_requests)
        raise AssertionError(path)

    def post(self, path, data):
        if path == "pulls":
            pr = dict(data, html_url="https://example.test/pull/new", state="open",
                      head={"ref": data["head"], "sha": self.branch}, merged_at=None)
            self.pull_requests.append(pr)
            return pr
        if data["ref"].startswith("refs/tags/"):
            self.tag = data["sha"]
            return {"object": {"sha": self.tag}}
        self.branch = data["sha"]
        return {"object": {"sha": self.branch}}

    def request(self, method, path, data=None):
        if method == "DELETE":
            self.assets = [a for a in self.assets if not path.endswith('/'+str(a['id']))]
            return
        self.assert_mutation(data)
        body = data["variables"]["input"]
        self.files["release"] = {f["path"]: base64.b64decode(f["contents"]).decode() for f in body["fileChanges"]["additions"]}
        self.branch = "release"
        self.commit = {"parents": [{"sha": "source"}], "files": [{"filename": n} for n in self.files["release"]],
                       "commit": {"message": body["message"]["headline"]+'\n\n'+body["message"]["body"],
                                  "verification": {"verified": True}}}
        return {"data": {"createCommitOnBranch": {"commit": {"oid": "release"}}}}

    def assert_mutation(self, data):
        assert data["variables"]["input"]["expectedHeadOid"] == "source"


class ReleaseTests(unittest.TestCase):
    def test_recovery_reuses_only_the_original_verified_complete_run(self):
        api = FakeGitHub()
        release.prepare(api, "0.8.0", "source", "123")
        self.assertEqual(release.recovery_commit(api, "0.8.0", "123"), "release")
        api.jobs[-1]["conclusion"] = "failure"
        with self.assertRaisesRegex(ValueError, "every original native package job"):
            release.recovery_commit(api, "0.8.0", "123")
        api.jobs[-1]["conclusion"] = "success"
        api.run["path"] = ".github/workflows/ci.yml"
        with self.assertRaisesRegex(ValueError, "original run"):
            release.recovery_commit(api, "0.8.0", "123")
        fresh = FakeGitHub()
        with self.assertRaisesRegex(ValueError, "did not prepare"):
            release.recovery_commit(fresh, "0.8.0", "123")
        self.assertIsNone(fresh.branch)

    def test_recovery_requires_windows_arm64_only_for_releases_that_build_it(self):
        api = FakeGitHub()
        release.prepare(api, "0.8.0", "source", "123")
        api.jobs = [job for job in api.jobs if job["name"] != "Package windows-arm64"]
        with self.assertRaisesRegex(ValueError, "every original native package job"):
            release.recovery_commit(api, "0.8.0", "123")
        del api.files["source"][release.TARGETS_FILE]
        self.assertEqual(release.recovery_commit(api, "0.8.0", "123"), "release")

    def test_windows_payload_checks_the_executable_and_runtime_architectures(self):
        import package

        def pe_image(machine):
            dos_header = b"MZ" + bytes(58) + (64).to_bytes(4, "little")
            return dos_header + b"PE\0\0" + machine.to_bytes(2, "little")

        with tempfile.TemporaryDirectory() as tmp:
            directory = Path(tmp)
            exe = directory / "rust-commander.exe"
            dll = directory / "vcruntime140.dll"
            for target, machine, wrong in [("windows-arm64", 0xAA64, 0x8664),
                                            ("windows-x64", 0x8664, 0xAA64)]:
                with self.subTest(target=target):
                    exe.write_bytes(pe_image(machine))
                    dll.write_bytes(pe_image(machine))
                    package.check_windows_payload(directory, target)
                    dll.write_bytes(pe_image(wrong))
                    with self.assertRaisesRegex(ValueError, dll.name):
                        package.check_windows_payload(directory, target)
                    dll.write_bytes(pe_image(machine))
                    exe.write_bytes(pe_image(wrong))
                    with self.assertRaisesRegex(ValueError, exe.name):
                        package.check_windows_payload(directory, target)
            dll.unlink()
            with self.assertRaisesRegex(ValueError, "no app-local runtime DLLs"):
                package.check_windows_payload(directory, target)

    @unittest.skipUnless(platform.system() == "Windows", "Requires the native MSVC build tools")
    def test_windows_stages_the_native_visual_cpp_runtime(self):
        import package
        arch = "arm64" if platform.machine().lower() in ("arm64", "aarch64") else "x64"
        with tempfile.TemporaryDirectory() as tmp:
            stage = Path(tmp)
            source = stage / "probe.rs"
            source.write_text("fn main() {}\n")
            subprocess.run(["rustc", source, "-o", stage / "rust-commander.exe"], check=True)
            package.windows_runtime(stage, arch)
            self.assertTrue((stage / "vcruntime140.dll").is_file())
            package.check_windows_payload(stage, f"windows-{arch}")

    def test_debian_package_ownership_ignores_diversion_notices(self):
        import package
        text = ('diversion by libc6 from: /lib64/ld-linux-x86-64.so.2\n'
                'diversion by libc6 to: /lib64/ld-linux-x86-64.so.2.usr-is-merged\n'
                'libc6:amd64: /lib64/ld-linux-x86-64.so.2\n')
        self.assertEqual(package.debian_package_owners(text), {'libc6'})
        self.assertEqual(package.debian_package_owners('liba, libb:amd64: /shared\n'), {'liba', 'libb'})
        self.assertEqual(package.debian_package_owners('diversion by libc6 from: /loader\n'), set())

    @unittest.skipUnless(platform.system() == 'Linux', 'ELF package ownership requires Linux')
    def test_linux_runtime_dependencies_have_valid_package_names(self):
        import package
        dependencies = package.linux_dependencies(Path('/bin/ls'))
        self.assertIn('libc6', dependencies)
        for name in dependencies:
            self.assertRegex(name, re.compile(r'^[a-z0-9][a-z0-9+.-]+$'))

    @unittest.skipUnless(platform.system() == 'Linux', 'Debian package tools require Linux')
    def test_debian_prerelease_normalization_preserves_payload_and_upgrade_order(self):
        import package
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            source = root / 'source'
            (source / 'DEBIAN').mkdir(parents=True)
            (source / 'usr/bin').mkdir(parents=True)
            payload = source / 'usr/bin/rust-commander'
            payload.write_text('#!/bin/sh\necho fixture\n')
            payload.chmod(0o755)
            for version in ('0.8.0-rc.1', '0.8.0'):
                (source / 'DEBIAN/control').write_text(
                    f'Package: rust-commander\nVersion: {version}\nArchitecture: amd64\n'
                    'Maintainer: Test <test@example.test>\nDescription: Disposable release fixture\n')
                archive = root / 'fixture.deb'
                subprocess.run(['dpkg-deb', '--build', '--root-owner-group', str(source), str(archive)],
                               check=True, capture_output=True)
                package.normalize_deb(archive, version)
                actual = subprocess.check_output(['dpkg-deb', '-f', str(archive), 'Version'], text=True).strip()
                self.assertEqual(actual, package.debian_version(version))
            extracted = root / 'extracted'
            subprocess.run(['dpkg-deb', '-x', str(archive), str(extracted)], check=True)
            restored = extracted / 'usr/bin/rust-commander'
            self.assertEqual(restored.read_bytes(), payload.read_bytes())
            self.assertTrue(os.access(restored, os.X_OK))
            subprocess.run(['dpkg', '--compare-versions', package.debian_version('0.8.0-rc.1'), 'lt', '0.8.0'], check=True)

    def test_offline_publication_rehearsal_resumes_after_interrupted_upload(self):
        api=FakeGitHub(); release.prepare(api,'0.8.0','source','123')
        with tempfile.TemporaryDirectory() as tmp:
            root=Path(tmp); directory=root/'dist/release';directory.mkdir(parents=True)
            shutil.copy2(release.ROOT/'jreleaser.json',root/'jreleaser.json')
            for target in release.TARGETS:
                assets={}
                for name in release.asset_names('0.8.0',target):
                    (directory/name).write_bytes(b'package fixture')
                    assets[name]={'sha256':release.digest(directory/name),'size':15}
                (directory/f'{target}.json').write_text(json.dumps({'version':'0.8.0','commit':'release','target':target,'assets':assets}))
            interrupted=False;uploaded=[]
            notes = {"id": 100, "name": "RELEASE.md", "size": 16000, "state": "uploaded"}
            def command(args,**kwargs):
                nonlocal interrupted
                if args[0]=='git':
                    return subprocess.CompletedProcess(args,0)
                config=json.loads(Path(args[args.index('-c')+1]).read_text())
                paths=[Path(f['path']) for f in config['files']['artifacts']]
                if args[1]=='checksum':
                    checksum=root/'out/jreleaser/checksums/checksums_sha256.txt'
                    checksum.parent.mkdir(parents=True,exist_ok=True)
                    checksum.write_text(''.join(f'{release.digest(p)}  {p.name}\n' for p in reversed(paths)))
                elif args[1]=='release':
                    if api.release is None:
                        api.release={'id':1,'draft':True,'prerelease':False,'html_url':'https://example.test/draft','body':'original'}
                        self.assertTrue(config["release"]["github"]["changelog"].get("enabled", True))
                        api.assets.append(notes.copy())
                    else:
                        self.assertFalse(config["release"]["github"]["changelog"]["enabled"])
                    for path in paths:
                        self.assertNotIn(path.name,uploaded)
                        uploaded.append(path.name)
                        api.assets.append({'id':len(uploaded),'name':path.name,'size':path.stat().st_size,'state':'uploaded','digest':'sha256:'+release.digest(path)})
                        if len(uploaded)==2 and not interrupted:
                            interrupted=True
                            raise subprocess.CalledProcessError(1,args)
                return subprocess.CompletedProcess(args,0)
            with patch.object(release,'ROOT',root),patch.object(release.subprocess,'run',command),patch.object(release.subprocess,'check_output',return_value='release\n'):
                with self.assertRaises(subprocess.CalledProcessError):
                    release.publish(api,'0.8.0','release',directory)
                api.release['body']='maintainer edits'
                result=release.publish(api,'0.8.0','release',directory)
                self.assertTrue(result['draft'])
                self.assertEqual(result['body'],'maintainer edits')
                self.assertCountEqual(uploaded, [*release.asset_names('0.8.0'),
                                                 'release-manifest.json', 'checksums_sha256.txt'])
                self.assertEqual([asset for asset in api.assets if asset["name"] == "RELEASE.md"], [notes])
                self.assertEqual(api.tag,'release')
                self.assertEqual(release.publish(api,'0.8.0','release',directory),result)
                api.release['draft']=False
                with self.assertRaises(ValueError):
                    release.publish(api,'0.8.0','release',directory)

    @unittest.skipUnless(platform.system() == 'Darwin', 'Mach-O relocation requires macOS')
    def test_macos_recursive_library_relocation_runs_without_original_libraries(self):
        import package
        with tempfile.TemporaryDirectory() as tmp:
            root=Path(tmp); original=root/'original'; original.mkdir()
            stage=root/'stage'; (stage/'MacOS').mkdir(parents=True)
            (original/'b.c').write_text('int b(void) { return 42; }\n')
            (original/'a.c').write_text('extern int b(void); int a(void) { return b(); }\n')
            (original/'main.c').write_text('extern int a(void); int main(void) { return a() != 42; }\n')
            env=dict(os.environ,MACOSX_DEPLOYMENT_TARGET='15.0')
            def clang(*args):
                subprocess.run(['clang','-Wl,-headerpad_max_install_names',*map(str,args)],env=env,check=True,capture_output=True)
            clang('-dynamiclib',original/'b.c','-o',original/'libb.dylib','-Wl,-install_name,'+str(original/'libb.dylib'))
            clang('-dynamiclib',original/'a.c','-o',original/'liba.dylib','-L'+str(original),'-lb','-Wl,-install_name,'+str(original/'liba.dylib'))
            clang(original/'main.c','-o',original/'main','-L'+str(original),'-la')
            binary=stage/'MacOS/main';shutil.copy2(original/'main',binary)
            libraries=package.stage_macos(original/'main',binary,stage)
            self.assertEqual({p.name for p in libraries},{'liba.dylib','libb.dylib'})
            shutil.rmtree(original)
            for path in [*libraries,binary]:
                subprocess.run(['codesign','--force','--sign','-',str(path)],check=True,capture_output=True)
            subprocess.run([str(binary)],check=True)

    def test_versions(self):
        for version in ("0.8.0", "1.2.3-rc.1", "0.0.0-alpha"):
            release.version_parts(version)
        for version in ("v1.0.0", "1.0", "01.0.0", "1.0.0-01", "1.0.0+meta", "65536.0.0", "1.0.0\n", "1٢.0.0", "$(evil)", "../x"):
            with self.subTest(version=version), self.assertRaises(ValueError):
                release.version_parts(version)

    def test_lockfile_only_changes_own_package(self):
        result = release.bump_files(MANIFEST, LOCK, "0.8.0-rc.1")
        self.assertEqual(result["Cargo.toml"], MANIFEST.replace('version = "0.7.0"', 'version = "0.8.0-rc.1"'))
        self.assertEqual(result["Cargo.lock"], LOCK.replace('version = "0.7.0"', 'version = "0.8.0-rc.1"'))

    def test_mismatched_lock_rejected(self):
        with self.assertRaises(ValueError):
            release.bump_files(MANIFEST, LOCK.replace('version = "0.7.0"', 'version = "0.6.0"'), "0.8.0")

    def test_unchanged_version_rejected_before_creating_an_empty_pr(self):
        api = FakeGitHub()
        with self.assertRaises(ValueError):
            release.prepare(api, "0.7.0", "source", "123")
        self.assertIsNone(api.branch)

    def test_prepare_and_retry_same_run(self):
        api = FakeGitHub()
        self.assertEqual(release.prepare(api, "0.8.0", "source", "123"), "release")
        self.assertEqual(release.prepare(api, "0.8.0", "source", "123"), "release")

    def test_other_run_cannot_take_over_branch(self):
        api = FakeGitHub(); release.prepare(api, "0.8.0", "source", "123")
        with self.assertRaises(ValueError):
            release.prepare(api, "0.8.0", "source", "124")

    def test_branch_changed_after_preparation(self):
        api = FakeGitHub(); release.prepare(api, "0.8.0", "source", "123")
        api.files["release"]["Cargo.toml"] += '\n# unexpected change\n'
        with self.assertRaises(ValueError):
            release.prepare(api, "0.8.0", "source", "123")

    def test_unverified_commit_rejected(self):
        api = FakeGitHub(); release.prepare(api, "0.8.0", "source", "123")
        api.commit["commit"]["verification"]["verified"] = False
        with self.assertRaises(ValueError):
            release.prepare(api, "0.8.0", "source", "123")

    def test_published_release_rejected_before_branch_write(self):
        api = FakeGitHub(); api.release = {"draft": False}
        with self.assertRaises(ValueError):
            release.prepare(api, "0.8.0", "source", "123")
        self.assertIsNone(api.branch)

    def test_conflicting_tag_rejected(self):
        api = FakeGitHub(); release.prepare(api, "0.8.0", "source", "123")
        api.tag = "different"
        with self.assertRaises(ValueError):
            release.prepare(api, "0.8.0", "source", "123")

    def test_upload_retry_preserves_complete_files_and_removes_only_empty_starter(self):
        api = FakeGitHub(); draft = {"id": 1, "draft": True}
        with tempfile.TemporaryDirectory() as tmp:
            directory = Path(tmp)
            for name in ("one", "two", "three"):
                (directory/name).write_text(name)
            api.assets = [{"id": 1, "name": "one", "state": "uploaded", "size": 3, "digest": "sha256:"+release.digest(directory/'one')},
                          {"id": 2, "name": "two", "state": "starter", "size": 0}]
            self.assertEqual(release.missing_assets(api,draft,directory,["one","two","three"]), ["three","two"])
            self.assertEqual([a['name'] for a in api.assets], ['one'])
            (directory/'one').write_text('modified')
            with self.assertRaises(ValueError):
                release.missing_assets(api,draft,directory,["one","two","three"])

    def test_only_one_completed_notes_attachment_is_allowed(self):
        api = FakeGitHub()
        draft = {"id": 1, "draft": True}
        notes = {"id": 1, "name": "RELEASE.md", "size": 16000, "state": "uploaded"}
        with tempfile.TemporaryDirectory() as tmp:
            directory = Path(tmp)
            api.assets = [notes]
            self.assertEqual(release.missing_assets(api, draft, directory, ["package.zip"]), ["package.zip"])
            for assets, error in (
                ([notes, dict(notes, id=2)], "Unexpected/duplicate release asset"),
                ([dict(notes, name="README.md")], "Unexpected/duplicate release asset"),
                ([dict(notes, size=0)], "Release notes attachment is empty"),
                ([dict(notes, state="starter")], "Release asset is not fully uploaded"),
            ):
                with self.subTest(assets=assets), self.assertRaisesRegex(ValueError, error):
                    api.assets = assets
                    release.missing_assets(api, draft, directory, [])

    def test_version_pr_reuses_only_an_open_or_merged_pr_for_the_tested_commit(self):
        api = FakeGitHub()
        version = "1.0.0-M1"
        commit = release.prepare(api, version, "source", "123")
        branch = f"release/v{version}"
        api.pull_requests = [
            {"html_url": "https://example.test/pull/old", "state": "closed",
             "head": {"ref": branch, "sha": "previous-release"}, "merged_at": None},
        ]
        draft = "https://example.test/release/current"
        env = {"GITHUB_RUN_ID": "456", "RELEASE_BUILD_RUN_ID": "123", "GITHUB_SERVER_URL": "https://github.com"}
        with patch.dict(os.environ, env):
            url = release.sync_pr(api, version, commit, draft)
            self.assertEqual(url, "https://example.test/pull/new")
            pr = api.pull_requests[-1]
            self.assertEqual(pr["head"], {"ref": branch, "sha": commit})
            self.assertEqual(pr["base"], "main")
            self.assertIn(draft, pr["body"])
            self.assertIn("actions/runs/123", pr["body"])
            self.assertEqual(release.sync_pr(api, version, commit, draft), url)
            pr.update(state="closed", merged_at="2026-12-12T10:00:00Z")
            self.assertEqual(release.sync_pr(api, version, commit, draft), url)
            self.assertEqual(len(api.pull_requests), 2)

    def test_complete_matrix_and_tampering(self):
        with tempfile.TemporaryDirectory() as tmp:
            directory = Path(tmp)
            for target in release.TARGETS:
                assets={}
                for name in release.asset_names("0.8.0",target):
                    (directory/name).write_bytes(b'package fixture')
                    assets[name]={"sha256":release.digest(directory/name),"size":15}
                (directory/f'{target}.json').write_text(json.dumps({"version":"0.8.0","commit":"abc","target":target,"assets":assets}))
            assets = release.validate_assets(directory, "0.8.0", "abc")
            self.assertEqual(len(assets), 8)
            self.assertIn("rust-commander-0.8.0-windows-arm64-setup.exe", assets)
            self.assertIn("rust-commander-0.8.0-windows-arm64.zip", assets)
            with self.assertRaises(ValueError):
                release.validate_assets(directory,"0.8.0","different")
            (directory/release.asset_names("0.8.0")[0]).write_bytes(b'tampered')
            with self.assertRaises(ValueError):
                release.validate_assets(directory,"0.8.0","abc")


if __name__ == '__main__':
    unittest.main(verbosity=2)
