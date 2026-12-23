import 'dart:convert';
import 'dart:io';

import 'package:crypto/crypto.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:promptly/features/updates/release_keys.dart';
import 'package:promptly/features/updates/updates.dart';

class _DownloadsTo extends UpdateService {
  const _DownloadsTo(this.folder, {super.signed});
  final Directory folder;

  @override
  Future<Directory> downloadFolder() async => folder;
}

void main() {
  test('versions compare by number, not by text', () {
    expect(isNewer('1.0.10', '1.0.9'), isTrue);
    expect(isNewer('v2.0.0', '1.9.9'), isTrue);
    expect(isNewer('1.0.1', '1.0.1'), isFalse);
    expect(isNewer('1.0.0', '1.0.1'), isFalse);
    expect(isNewer('1.1.0-beta', '1.0.1'), isFalse, reason: 'not a plain version');
  });

  test('a GitHub release reads its version and the file each kind of install updates from', () {
    final r = Release.fromGitHub({
      'tag_name': 'v1.2.3',
      'html_url': 'https://github.com/jasondwhyte/Promptly/releases/tag/v1.2.3',
      'assets': [
        {'name': 'promptly-1.2.3-windows-x64.zip', 'browser_download_url': 'https://z', 'size': 10},
        {
          'name': 'promptly-1.2.3-windows-x64-setup.exe',
          'browser_download_url': 'https://s',
          'size': 20,
        },
        {'name': 'promptly-1.2.3-linux-x64.tar.gz', 'browser_download_url': 'https://t', 'size': 30},
        {'name': 'promptly_1.2.3_amd64.deb', 'browser_download_url': 'https://d', 'size': 40},
        {'name': 'promptly-1.2.3-macos.dmg', 'browser_download_url': 'https://m', 'size': 50},
        {'name': 'promptly-1.2.3-android.apk', 'browser_download_url': 'https://a', 'size': 60},
        {'name': 'promptly-1.2.3-android.aab', 'browser_download_url': 'https://b', 'size': 70},
      ],
    })!;
    expect(r.version, '1.2.3');
    expect(r.pageUrl, endsWith('/v1.2.3'));
    final installer = r.assetFor(InstallKind.windowsInstaller)!;
    expect(installer.url, 'https://s');
    expect(installer.size, 20);
    expect(r.assetFor(InstallKind.windowsZip)!.url, 'https://s', reason: 'the zip moves to the installer');
    expect(r.assetFor(InstallKind.linuxTarball)!.url, 'https://t');
    expect(r.assetFor(InstallKind.linuxDeb)!.url, 'https://d');
    expect(r.assetFor(InstallKind.androidApk)!.url, 'https://a', reason: 'the APK, not the bundle for Play');
    expect(r.assetFor(InstallKind.manual), isNull);
  });

  test('a release without the files, or without a version tag', () {
    final bare = Release.fromGitHub({'tag_name': 'v1.0.2', 'assets': []})!;
    for (final kind in InstallKind.values) {
      expect(bare.assetFor(kind), isNull);
    }
    expect(Release.fromGitHub({'tag_name': 'nightly'}), isNull);
    expect(Release.fromGitHub('nonsense'), isNull);
  });

  group('swapping in a new tarball', () {
    late Directory root, dir;
    setUp(() {
      root = Directory.systemTemp.createTempSync('promptly-swap');
      dir = Directory('${root.path}/promptly-1.0.0-linux-x64')..createSync();
      File('${dir.path}/promptly').writeAsStringSync('old');
    });
    tearDown(() => root.deleteSync(recursive: true));

    File tarball(Map<String, String> files) {
      final src = Directory('${root.path}/src')..createSync();
      files.forEach((path, text) => File('${src.path}/$path')
        ..createSync(recursive: true)
        ..writeAsStringSync(text));
      final out = File('${root.path}/new.tar.gz');
      final r = Process.runSync('tar', ['-czf', out.path, '-C', src.path, ...files.keys.map((p) => p.split('/').first).toSet()]);
      expect(r.exitCode, 0);
      src.deleteSync(recursive: true);
      return out;
    }

    // Folders of the person's own beside the app, with names an update
    // might have picked.
    void neighbours() {
      for (final name in ['.old', '.update', '.bak']) {
        File('${dir.path}$name/keep')
          ..createSync(recursive: true)
          ..writeAsStringSync('mine');
      }
    }

    List<String> beside() => [for (final e in root.listSync()) e.path.split('/').last]..sort();

    void neighboursKept() {
      for (final name in ['.old', '.update', '.bak']) {
        expect(File('${dir.path}$name/keep').readAsStringSync(), 'mine');
      }
    }

    test('the new version takes the folder\'s place and name', () async {
      neighbours();
      final src = tarball({'promptly-2.0.0-linux-x64/promptly': 'new'});
      final work = (await const UpdateService().swapFolder(src, dir))!;
      expect(File('${dir.path}/promptly').readAsStringSync(), 'new');
      expect(File('${work.path}/old/promptly').readAsStringSync(), 'old', reason: 'removed once this copy quits');
      expect(work.parent.path, root.path);
      neighboursKept();
    });

    test('files of the person\'s own in the folder move along', () async {
      void put(String path, String text) => File('${dir.path}/$path')
        ..createSync(recursive: true)
        ..writeAsStringSync(text);
      put('README.txt', 'old readme');
      put('lib/libapp.so', 'old lib');
      put('notes.txt', 'mine');
      put('backup/keys/id', 'mine');
      put('lib/python/x.py', 'mine');
      if (!Platform.isWindows) Link('${dir.path}/link').createSync('/nowhere');
      final src = tarball({
        for (final (path, text) in [('promptly', 'new'), ('README.txt', 'new readme'), ('lib/libapp.so', 'new lib')])
          'promptly-2.0.0-linux-x64/$path': text,
      });
      expect(await const UpdateService().swapFolder(src, dir), isNotNull);
      String read(String path) => File('${dir.path}/$path').readAsStringSync();
      expect([read('promptly'), read('README.txt'), read('lib/libapp.so')], ['new', 'new readme', 'new lib']);
      for (final path in ['notes.txt', 'backup/keys/id', 'lib/python/x.py']) {
        expect(read(path), 'mine', reason: path);
      }
      if (!Platform.isWindows) expect(Link('${dir.path}/link').targetSync(), '/nowhere');
    });

    test('the old folder stays when something in it is in the new version\'s way', () async {
      final tarred = tarball({'promptly-2.0.0-linux-x64/promptly': 'new', 'promptly-2.0.0-linux-x64/extras': 'new'});
      File('${dir.path}/extras/notes.txt')
        ..createSync(recursive: true)
        ..writeAsStringSync('mine');
      expect(await const UpdateService().swapFolder(tarred, dir), isNull, reason: 'nothing to remove');
      expect(File('${dir.path}/promptly').readAsStringSync(), 'new');
      expect(File('${dir.path}/extras').readAsStringSync(), 'new');
      final kept = root.listSync().whereType<Directory>().singleWhere((d) => d.path.contains('-old-'));
      expect(File('${kept.path}/old/extras/notes.txt').readAsStringSync(), 'mine');
    });

    test('a tarball without the app leaves the folder and its neighbours alone', () async {
      neighbours();
      final src = tarball({'something-else/readme': 'x'});
      final before = beside();
      await expectLater(const UpdateService().swapFolder(src, dir), throwsA(isA<UpdateError>()));
      expect(File('${dir.path}/promptly').readAsStringSync(), 'old');
      neighboursKept();
      expect(beside(), before, reason: 'its own work folder is gone again');
    });

    test('each download gets a new folder only this user can change', () async {
      final a = await const UpdateService().downloadFolder();
      final b = await const UpdateService().downloadFolder();
      addTearDown(() {
        a.deleteSync();
        b.deleteSync();
      });
      expect(a.path, isNot(b.path));
      if (!Platform.isWindows) {
        expect(a.statSync().mode & 0x12, 0, reason: 'no writing for the group or anyone else');
      }
    });

    test('a download that is cut off says so and leaves nothing behind', () async {
      final server = await ServerSocket.bind(InternetAddress.loopbackIPv4, 0);
      addTearDown(server.close);
      server.listen((socket) async {
        await socket.first;
        socket.write('HTTP/1.1 200 OK\r\nContent-Length: 100\r\n\r\nonly this');
        await socket.flush();
        socket.destroy();
      });
      final service = _DownloadsTo(Directory('${root.path}/download')..createSync());
      final url = 'http://127.0.0.1:${server.port}/x';
      final asset = ReleaseAsset(name: 'promptly.tar.gz', url: url, size: 100);
      final list = ReleaseAsset(name: 'SHA256SUMS', url: url, size: 100);
      final signature = ReleaseAsset(name: 'SHA256SUMS.sig', url: url, size: 100);
      final release = Release(version: '9.0.0', pageUrl: '', assets: [asset, list, signature]);
      await expectLater(
        service.download(release, asset, (_) {}),
        throwsA(isA<UpdateError>().having((e) => e.message, 'message', startsWith('The download failed.'))),
      );
      expect(service.folder.existsSync(), isFalse);
    });

    test('only the file that was signed for this version is taken', () async {
      final served = <String, String>{};
      final asked = <String>[];
      final server = await HttpServer.bind(InternetAddress.loopbackIPv4, 0);
      addTearDown(() => server.close(force: true));
      server.listen((request) async {
        final name = request.uri.pathSegments.last;
        asked.add(name);
        request.response.write(served[name]);
        await request.response.close();
      });
      Release release(String version) => Release(version: version, pageUrl: '', assets: [
            for (final e in served.entries)
              ReleaseAsset(
                name: e.key,
                url: 'http://127.0.0.1:${server.port}/${Uri.encodeComponent(e.key)}',
                size: utf8.encode(e.value).length,
              ),
          ]);
      const name = 'promptly-9.0.0-linux-x64.tar.gz';
      final sums = '${sha256.convert(utf8.encode('the app'))}  $name\n';
      Future<String> download(Map<String, String> files, {String version = '9.0.0', String file = name}) async {
        served
          ..clear()
          ..addAll(files);
        asked.clear();
        final service = _DownloadsTo(
          Directory('${root.path}/download')..createSync(),
          signed: (keys, list, signature) => utf8.decode(list) == sums && signature == 'by the release key',
        );
        final r = release(version);
        try {
          final got = await service.download(r, r.assetNamed(file)!, (_) {});
          final text = got.readAsStringSync();
          await service.discard(got);
          return text;
        } on UpdateError catch (e) {
          expect(service.folder.existsSync(), isFalse);
          return e.message;
        }
      }

      const signature = 'by the release key';
      final good = {name: 'the app', 'SHA256SUMS': sums, 'SHA256SUMS.sig': signature};
      expect(await download(good), 'the app');

      final unsigned = startsWith("This update isn't signed with Promptly's own key");
      expect(await download({name: 'the app', 'SHA256SUMS': sums}), unsigned, reason: 'no signature');
      expect(await download({name: 'the app', 'SHA256SUMS.sig': signature}), unsigned, reason: 'no list');
      expect(await download({...good, 'SHA256SUMS.sig': 'by another'}), unsigned);
      expect(await download({...good, 'SHA256SUMS': '$sums '}), unsigned, reason: 'a changed list');
      expect(asked, isNot(contains(name)), reason: 'the update itself is not even fetched');
      expect(await download(good, version: '9.1.0'), unsigned, reason: 'an older release passed off as a new one');
      const other = 'promptly-9.0.0-other.tar.gz';
      expect(await download({...good, other: 'x'}, file: other), unsigned, reason: 'not on the list');
      expect(await download({...good, name: 'the opp'}), startsWith('The download did not match'));
    });

    test('there is a key that releases are signed with', () {
      expect(releaseKeys, isNotEmpty);
      for (final key in releaseKeys) {
        expect(key, matches(RegExp(r'^(sk-)?ssh-ed25519(@openssh\.com)? [A-Za-z0-9+/=]+( .+)?$')));
      }
    });

    test('a used download goes, with its folder', () async {
      final dir = await const UpdateService().downloadFolder();
      addTearDown(() {
        if (dir.existsSync()) dir.deleteSync(recursive: true);
      });
      final file = File('${dir.path}/promptly-1.1.0-linux-x64.tar.gz')..writeAsStringSync('x');
      // A copy that cannot update itself fails at once, and still cleans up.
      await expectLater(const UpdateService().install(InstallKind.manual, file), throwsA(isA<UpdateError>()));
      expect(file.existsSync(), isFalse);
      expect(dir.existsSync(), isFalse);
    });

    test('only the download goes, not anything else beside it', () async {
      final dir = await Directory.systemTemp.createTemp('promptly-test-');
      addTearDown(() => dir.deleteSync(recursive: true));
      final file = File('${dir.path}/promptly.apk')..writeAsStringSync('x');
      final other = File('${dir.path}/other')..writeAsStringSync('keep');
      await const UpdateService().discard(file);
      expect(file.existsSync(), isFalse);
      expect(other.readAsStringSync(), 'keep');
    });
  });
}
