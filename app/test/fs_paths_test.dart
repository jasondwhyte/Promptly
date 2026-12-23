import 'dart:io';

import 'package:flutter_test/flutter_test.dart';
import 'package:promptly/features/files/fs.dart';

void main() {
  test('Windows paths keep their drive and backslashes', () {
    final fs = LocalFs(windows: true);
    expect(fs.parent(r'C:\Users\Alice\notes.txt'), r'C:\Users\Alice');
    expect(fs.join(fs.parent(r'C:\Users\Alice\notes.txt'), 'todo.txt'), r'C:\Users\Alice\todo.txt');
    expect(fs.parent(r'C:\Users'), r'C:\');
    expect(fs.parent(r'C:\'), r'C:\');
    expect(fs.isRoot(r'C:\'), isTrue);
    expect(fs.parent('C:/Users/Alice/'), r'C:\Users');
    expect(fs.parent(r'\\nas\share\photos\a.jpg'), r'\\nas\share\photos');
    expect(fs.parent(r'\\nas\share\photos'), r'\\nas\share\');
    expect(fs.isRoot(r'\\nas\share\'), isTrue);
    expect([for (final c in fs.crumbs(r'D:\work\src')) c.path], [r'D:\', r'D:\work', r'D:\work\src']);
  });

  test('POSIX paths are unchanged', () {
    final fs = LocalFs(windows: false);
    expect(fs.parent('/home/me/a.txt'), '/home/me');
    expect(fs.parent('/home'), '/');
    expect(fs.isRoot('/'), isTrue);
    expect([for (final c in fs.crumbs('/home/me')) c.path], ['/', '/home', '/home/me']);
  });

  test('renaming a file here never replaces another', () async {
    final dir = Directory.systemTemp.createTempSync('promptly-rename');
    addTearDown(() => dir.deleteSync(recursive: true));
    final fs = LocalFs();
    String at(String name) => fs.join(dir.path, name);
    File(at('a.txt')).writeAsStringSync('a');
    File(at('b.txt')).writeAsStringSync('b');
    Directory(at('folder')).createSync();
    final refused = throwsA(contains('There is already something called'));
    await expectLater(fs.rename(at('a.txt'), at('b.txt')), refused);
    await expectLater(fs.rename(at('a.txt'), at('folder')), refused);
    await expectLater(fs.rename(at('folder'), at('b.txt')), refused);
    expect(File(at('a.txt')).readAsStringSync(), 'a');
    expect(File(at('b.txt')).readAsStringSync(), 'b');

    // Capitals only: another name here, the same file on a Mac or Windows.
    await fs.rename(at('a.txt'), at('A.txt'));
    expect([for (final e in await fs.list(dir.path)) e.name], containsAll(['A.txt', 'b.txt', 'folder']));
    await fs.rename(at('folder'), at('c'));
    expect(Directory(at('c')).existsSync(), isTrue);
    if (!Platform.isWindows) {
      Link(at('broken')).createSync(at('nowhere'));
      await expectLater(fs.rename(at('b.txt'), at('broken')), refused);
    }
  });
}
