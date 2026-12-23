import 'package:material_ui/material_ui.dart';
import 'package:flutter_riverpod/flutter_riverpod.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:promptly/core/engine/engine.dart';
import 'package:promptly/features/files/device_files.dart';
import 'package:promptly/features/files/left_copies.dart';

import 'widget_test.dart';

/// This device's side of a copy on a phone, recorded instead of done.
class FakeDeviceFiles extends DeviceFiles {
  FakeDeviceFiles({this.savesWithDialog = false});

  @override
  final bool savesWithDialog;

  List<PickedFile> picks = const [];
  String? saveTo;
  final List<String> calls = [];
  int _scratch = 0;

  @override
  Future<List<PickedFile>> pick() async {
    calls.add('pick');
    return picks;
  }

  @override
  Future<String?> saveLocation(String name) async {
    calls.add('save as $name');
    return saveTo;
  }

  @override
  Future<String> scratchPath(String name) async => '/cache/${++_scratch}/$name';

  @override
  Future<void> share(String path, {Rect? origin}) async => calls.add('share $path');

  @override
  Future<void> open(String path, {Rect? origin}) async => calls.add('open $path');
}

void phone(WidgetTester tester) {
  tester.view.physicalSize = const Size(360, 760);
  tester.view.devicePixelRatio = 1.0;
  addTearDown(tester.view.reset);
}

Future<void> openFiles(WidgetTester tester, FakeEngine engine, FakeDeviceFiles device) async {
  engine.connectedSessionId = 7;
  engine.records['hosts'] = {'h1': hostJson('h1', 'web-1')};
  await tester.pumpWidget(appWith(engine, deviceFiles: device));
  await tester.pumpAndSettle();
  await tester.tap(find.byKey(const Key('host-row-h1')));
  await tester.pumpAndSettle();
  await tester.pump(const Duration(milliseconds: 100));
  await tester.pumpAndSettle();
  await tester.tap(find.byKey(const Key('session-files')));
  await tester.pumpAndSettle();
}

Future<void> entryAction(WidgetTester tester, String name, String action) async {
  await tester.tap(find.byKey(Key('entry-menu-$name')));
  await tester.pumpAndSettle();
  await tester.tap(find.text(action));
  await tester.pump();
  await tester.pump();
}

void main() {
  testWidgets('on a phone, files picked on the device upload into the folder on show', (tester) async {
    phone(tester);
    final engine = FakeEngine();
    final device = FakeDeviceFiles()
      ..picks = const [
        (path: '/picked/report.pdf', name: 'report.pdf'),
        (path: '/picked/notes.txt', name: 'notes.txt'),
      ];
    await openFiles(tester, engine, device);
    expect(find.byKey(const Key('local-pane')), findsNothing, reason: 'one pane');

    await tester.tap(find.byKey(const Key('remote-upload')));
    await tester.pumpAndSettle();
    expect(find.text('Replace notes.txt?'), findsOneWidget, reason: 'the server already has one');
    await tester.tap(find.text('Cancel'));
    await tester.pumpAndSettle();
    expect(engine.fileCalls.where((c) => c.startsWith('upload')), isEmpty, reason: 'nothing is sent on Cancel');

    await tester.tap(find.byKey(const Key('remote-upload')));
    await tester.pumpAndSettle();
    await tester.tap(find.byKey(const Key('files-replace-ok')));
    await tester.pumpAndSettle();
    expect(engine.fileCalls.where((c) => c.startsWith('upload')), [
      'upload /picked/report.pdf /home/ops/report.pdf',
      'upload /picked/notes.txt /home/ops/notes.txt (replace)',
    ]);
    expect(find.text('Transfers'), findsOneWidget);
    expect(find.text('Done · 10 B'), findsNWidgets(2));
  });

  testWidgets('a file that reached the server after the list was shown is not replaced unasked', (tester) async {
    phone(tester);
    final engine = FakeEngine();
    final device = FakeDeviceFiles()
      ..picks = const [
        (path: '/picked/report.pdf', name: 'report.pdf'),
        (path: '/elsewhere/report.pdf', name: 'report.pdf'),
      ];
    await openFiles(tester, engine, device);
    expect(find.text('report.pdf'), findsNothing, reason: 'not there when listed');
    engine.remoteFiles['/home/ops'] = [
      ...engine.remoteFiles['/home/ops']!,
      FileEntry(
        name: 'report.pdf',
        isDir: false,
        isSymlink: false,
        size: BigInt.from(9),
        modified: BigInt.zero,
        permissions: 0x1A4,
        owner: 'ops',
        group: 'ops',
      ),
    ];

    await tester.tap(find.byKey(const Key('remote-upload')));
    await tester.pumpAndSettle();
    expect(find.text('Replace report.pdf?'), findsOneWidget);
    await tester.tap(find.text('Cancel'));
    await tester.pumpAndSettle();
    expect(engine.fileCalls.where((c) => c.startsWith('upload')), isEmpty);

    await tester.tap(find.byKey(const Key('remote-upload')));
    await tester.pumpAndSettle();
    await tester.tap(find.byKey(const Key('files-replace-ok')));
    await tester.pumpAndSettle();
    expect(engine.fileCalls.where((c) => c.startsWith('upload')), [
      'upload /picked/report.pdf /home/ops/report.pdf (replace)',
    ], reason: 'one upload per name');
    expect(find.textContaining('share a name'), findsOneWidget);
  });

  test('names from the server stay inside the download folder', () {
    expect(localFileName('report.pdf'), 'report.pdf');
    expect(localFileName(r'..\..\target.txt'), 'target.txt');
    expect(localFileName('../../target.txt'), 'target.txt');
    expect(localFileName('..'), 'download');
    expect(localFileName(r'folder\'), 'download');
    expect(localFileName('a:b?.txt'), 'a_b_.txt');
    expect(localFileName('notes. '), 'notes');
    expect(localFileName('CON'), 'download-CON');
    expect(localFileName('lpt1.txt'), 'download-lpt1.txt');
    expect(localFileName('console.log'), 'console.log');
    // Shown as "photo_exe.jpg" if the character that turns the text stays.
    expect(localFileName('photo_\u202Egpj.exe'), 'photo__gpj.exe');
  });

  testWidgets('an upload in progress shows how far it has got and can be cancelled', (tester) async {
    phone(tester);
    final engine = FakeEngine()..finishTransfers = false;
    final device = FakeDeviceFiles()..picks = const [(path: '/picked/big.iso', name: 'big.iso')];
    await openFiles(tester, engine, device);
    await tester.tap(find.byKey(const Key('remote-upload')));
    await tester.pump();
    await tester.pump();
    expect(find.text('0 B of 10 B'), findsOneWidget);
    expect(find.byType(LinearProgressIndicator), findsOneWidget);

    await tester.tap(find.byTooltip('Cancel upload of big.iso'));
    await tester.pump();
    expect(engine.fileCalls.last, 'cancel 1');
    expect(find.text('Cancelled'), findsOneWidget);
    expect(find.byTooltip('Cancel upload of big.iso'), findsNothing, reason: 'nothing left to cancel');
    await tester.tap(find.text('Clear finished'));
    await tester.pump();
    expect(find.text('Transfers'), findsNothing);
  });

  testWidgets('a cancelled copy that could not be tidied up says so', (tester) async {
    phone(tester);
    final engine = FakeEngine()
      ..finishTransfers = false
      ..cancelError = 'Cancelled, but the part-copied file could not be removed: The server would not allow that.';
    final device = FakeDeviceFiles()..picks = const [(path: '/picked/big.iso', name: 'big.iso')];
    await openFiles(tester, engine, device);
    await tester.tap(find.byKey(const Key('remote-upload')));
    await tester.pump();
    await tester.pump();
    await tester.tap(find.byTooltip('Cancel upload of big.iso'));
    await tester.pump();
    expect(find.text('Cancelled'), findsOneWidget);
    expect(find.textContaining('could not be removed'), findsOneWidget);
  });

  testWidgets('on a phone a download is fetched, then offered to save or send', (tester) async {
    phone(tester);
    final engine = FakeEngine()..finishTransfers = false;
    final device = FakeDeviceFiles();
    await openFiles(tester, engine, device);

    await entryAction(tester, 'notes.txt', 'Download to this device');
    expect(engine.fileCalls.last, 'download /home/ops/notes.txt /cache/1/notes.txt (replace)');
    expect(device.calls, isEmpty, reason: 'not shared until it has all arrived');

    engine.finishAll();
    await tester.pump(const Duration(milliseconds: 400));
    await tester.pump();
    expect(device.calls, ['share /cache/1/notes.txt']);
    expect(find.text('Done · 2.0 KB'), findsOneWidget);
  });

  testWidgets('"Open in another app" fetches the file and hands it on, unless cancelled', (tester) async {
    phone(tester);
    final engine = FakeEngine()..finishTransfers = false;
    final device = FakeDeviceFiles();
    await openFiles(tester, engine, device);

    await entryAction(tester, 'notes.txt', 'Open in another app');
    expect(engine.fileCalls.last, 'download /home/ops/notes.txt /cache/1/notes.txt (replace)');
    await tester.tap(find.byTooltip('Cancel download of notes.txt'));
    await tester.pump();
    engine.finishAll();
    await tester.pump(const Duration(milliseconds: 400));
    expect(device.calls, isEmpty, reason: 'a cancelled download opens nothing');

    engine.finishTransfers = true;
    await entryAction(tester, 'notes.txt', 'Open in another app');
    await tester.pump();
    expect(device.calls, ['open /cache/2/notes.txt']);
  });

  testWidgets('a narrow window on a computer saves a download where the save dialog says', (tester) async {
    phone(tester);
    final engine = FakeEngine();
    final device = FakeDeviceFiles(savesWithDialog: true)..saveTo = '/home/me/Downloads/notes.txt';
    await openFiles(tester, engine, device);
    await entryAction(tester, 'notes.txt', 'Download to this device');
    await tester.pump();
    expect(device.calls, ['save as notes.txt'], reason: 'no share sheet');
    expect(engine.fileCalls.last, 'download /home/ops/notes.txt /home/me/Downloads/notes.txt (replace)');

    // Cancelling the dialog downloads nothing.
    device.saveTo = null;
    await entryAction(tester, 'notes.txt', 'Download to this device');
    await tester.pump();
    expect(engine.fileCalls.where((c) => c.startsWith('download')), hasLength(1));
  });

  testWidgets('the save dialog is offered a name that reads as what it is', (tester) async {
    phone(tester);
    const name = 'photo\u202Egnp.exe';
    final engine = FakeEngine();
    engine.remoteFiles['/home/ops']!.add(
      FileEntry(
        name: name,
        isDir: false,
        isSymlink: false,
        size: BigInt.one,
        modified: BigInt.zero,
        permissions: 0x1A4,
        owner: 'ops',
        group: 'ops',
      ),
    );
    final device = FakeDeviceFiles(savesWithDialog: true);
    await openFiles(tester, engine, device);
    await entryAction(tester, name, 'Download to this device');
    expect(device.calls, ['save as photo_gnp.exe']);
  });

  /// Upload big.iso, still running, and go back to the session.
  Future<void> leaveAnUpload(WidgetTester tester, FakeEngine engine) async {
    final device = FakeDeviceFiles()..picks = const [(path: '/picked/big.iso', name: 'big.iso')];
    await openFiles(tester, engine, device);
    await tester.tap(find.byKey(const Key('remote-upload')));
    await tester.pump();
    await tester.pump();
    await tester.tap(find.byTooltip('Back to the session'));
    await tester.pump();
    await tester.pump(const Duration(seconds: 1));
    expect(find.byKey(const Key('remote-upload')), findsNothing, reason: 'the file browser is gone');
  }

  testWidgets('a copy still running when Files is left carries on, and says how it ended', (tester) async {
    phone(tester);
    final engine = FakeEngine()..finishTransfers = false;
    await leaveAnUpload(tester, engine);
    await tester.pump(const Duration(seconds: 3));
    expect(engine.fileCalls, isNot(contains('close 3')));
    expect(find.byType(SnackBar), findsNothing);

    engine.finishAll();
    await tester.pump(const Duration(seconds: 1));
    await tester.pump();
    expect(find.text('big.iso is uploaded.'), findsOneWidget);
    expect(engine.fileCalls.last, 'close 3', reason: 'the browser is let go of once nothing needs it');
  });

  testWidgets('a copy that fails after Files is left says so', (tester) async {
    phone(tester);
    final engine = FakeEngine()..finishTransfers = false;
    await leaveAnUpload(tester, engine);
    engine.transfers[0] = FileTransfer(
      id: 1,
      name: 'big.iso',
      upload: true,
      done: BigInt.two,
      total: BigInt.from(10),
      finished: true,
      cancelled: false,
      error: 'The connection was lost.',
    );
    await tester.pump(const Duration(seconds: 1));
    await tester.pump();
    expect(find.text('big.iso was not uploaded: The connection was lost.'), findsOneWidget);
  });

  testWidgets('opening Files again shows the copies left running, and they can be cancelled', (tester) async {
    phone(tester);
    final engine = FakeEngine()..finishTransfers = false;
    await leaveAnUpload(tester, engine);
    await tester.tap(find.byKey(const Key('session-files')));
    await tester.pumpAndSettle();
    expect(engine.fileCalls.where((c) => c.startsWith('open')), hasLength(1), reason: 'the same file browser');
    expect(find.text('notes.txt'), findsOneWidget);
    expect(find.text('0 B of 10 B'), findsOneWidget);
    await tester.tap(find.byTooltip('Cancel upload of big.iso'));
    await tester.pump(const Duration(seconds: 2));
    expect(engine.fileCalls.last, 'cancel 1');
    expect(find.text('Cancelled'), findsOneWidget);
    expect(find.byType(SnackBar), findsNothing, reason: 'it is on show already');
  });

  testWidgets('a download that ends after Files is left can still be shared', (tester) async {
    phone(tester);
    final engine = FakeEngine()..finishTransfers = false;
    final device = FakeDeviceFiles();
    await openFiles(tester, engine, device);
    await entryAction(tester, 'notes.txt', 'Download to this device');
    await tester.tap(find.byTooltip('Back to the session'));
    await tester.pump();
    await tester.pump(const Duration(seconds: 1));
    engine.finishAll();
    await tester.pump(const Duration(seconds: 1));
    await tester.pumpAndSettle();
    expect(find.text('notes.txt is downloaded.'), findsOneWidget);
    expect(device.calls, isEmpty, reason: 'no share sheet out of the blue');
    await tester.tap(find.text('Share'));
    await tester.pump();
    expect(device.calls, ['share /cache/1/notes.txt']);
  });

  testWidgets('each download that ends after Files is left can be shared, whatever else ended', (tester) async {
    phone(tester);
    final engine = FakeEngine()..finishTransfers = false;
    final device = FakeDeviceFiles()..picks = const [(path: '/picked/big.iso', name: 'big.iso')];
    await openFiles(tester, engine, device);
    await entryAction(tester, 'notes.txt', 'Download to this device');
    await entryAction(tester, 'notes.txt', 'Download to this device');
    await tester.tap(find.byKey(const Key('remote-upload')));
    await tester.pump();
    await tester.pump();
    await tester.tap(find.byTooltip('Back to the session'));
    await tester.pump();
    await tester.pump(const Duration(seconds: 1));
    engine.finishAll();
    engine.transfers[2] = FileTransfer(
      id: 3,
      name: 'big.iso',
      upload: true,
      done: BigInt.two,
      total: BigInt.from(10),
      finished: true,
      cancelled: false,
      error: 'The disk is full.',
    );
    await tester.pump(const Duration(seconds: 1));
    await tester.pumpAndSettle();
    expect(find.text('1 of 3 files were not copied. big.iso: The disk is full.'), findsOneWidget);
    await tester.pump(const Duration(seconds: 10));
    await tester.pumpAndSettle();
    expect(find.text('notes.txt is downloaded.'), findsOneWidget);
    await tester.tap(find.text('Share'));
    await tester.pumpAndSettle();
    expect(find.text('notes.txt is downloaded.'), findsOneWidget, reason: 'the other one');
    await tester.tap(find.text('Share'));
    await tester.pumpAndSettle();
    expect(device.calls, ['pick', 'share /cache/1/notes.txt', 'share /cache/2/notes.txt']);
  });

  testWidgets('a copy that ends just before Files is left is not lost', (tester) async {
    // Two downloads and an upload have ended; the screen saw only the first.
    final engine = FakeEngine();
    for (final (id, error) in [(1, null), (2, null), (3, 'The disk is full.')]) {
      engine.transfers.add(
        FileTransfer(
          id: id,
          name: 'file-$id',
          upload: id == 3,
          done: BigInt.one,
          total: BigInt.one,
          finished: true,
          cancelled: false,
          error: error,
        ),
      );
    }
    final container = ProviderContainer(overrides: [engineProvider.overrideWithValue(engine)]);
    addTearDown(container.dispose);
    const share = (then: CopyThen.share, path: '/cache/2/file-2');
    container.read(leftCopiesProvider.notifier).leave(session: 1, browser: 3, seen: {1}, after: {2: share});
    await tester.pump(const Duration(seconds: 1));
    await tester.pump();
    final told = container.read(leftCopiesProvider);
    expect([for (final e in told) e.text], [
      '1 of 2 files were not copied. file-3: The disk is full.',
      'file-2 is downloaded.',
    ]);
    expect(told.last.next, share);
    expect(engine.fileCalls.last, 'close 3');
  });

  testWidgets('a copy that ended while away is told on opening Files again, too', (tester) async {
    phone(tester);
    final engine = FakeEngine()..finishTransfers = false;
    await leaveAnUpload(tester, engine);
    engine.finishAll();
    await tester.tap(find.byKey(const Key('session-files')));
    await tester.pumpAndSettle();
    expect(find.text('big.iso is uploaded.'), findsOneWidget);
  });

  testWidgets('the phone file browser and its transfers fit at double text size', (tester) async {
    phone(tester);
    final engine = FakeEngine()..finishTransfers = false;
    final device = FakeDeviceFiles()
      ..picks = const [
        (
          path: '/picked/a-rather-long-file-name-for-a-phone.tar.gz',
          name: 'a-rather-long-file-name-for-a-phone.tar.gz',
        ),
      ];
    await openFiles(tester, engine, device);
    // Large text from here, on this screen only.
    tester.platformDispatcher.textScaleFactorTestValue = 2.0;
    addTearDown(tester.platformDispatcher.clearTextScaleFactorTestValue);
    await tester.pump();
    await tester.tap(find.byKey(const Key('remote-upload')));
    await tester.pump();
    await tester.pump();
    expect(find.byKey(const Key('transfer-1')), findsOneWidget);
    expect(tester.takeException(), isNull);
    await tester.tap(find.byKey(const Key('entry-menu-notes.txt')));
    await tester.pump(const Duration(milliseconds: 400));
    expect(find.text('Open in another app'), findsOneWidget);
    expect(tester.takeException(), isNull);
  });
}
