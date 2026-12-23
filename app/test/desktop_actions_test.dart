import 'package:flutter/foundation.dart' show debugDefaultTargetPlatformOverride;
import 'package:flutter/services.dart';
import 'package:flutter_riverpod/flutter_riverpod.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:go_router/go_router.dart';
import 'package:material_ui/material_ui.dart';
import 'package:promptly/core/engine/engine.dart';
import 'package:promptly/features/sessions/session_manager.dart';
import 'package:promptly/features/sessions/session_body.dart';
import 'package:promptly/features/sessions/session_manager.dart';
import 'package:promptly/features/terminal/terminal_view.dart';
import 'package:promptly/features/workspace/desktop_actions.dart';

import 'widget_test.dart';

/// One saved host, and a terminal with something selected in it.
class SelectionEngine extends FakeEngine {
  SelectionEngine() {
    connectedSessionId = 7;
    records['hosts'] = {'h1': hostJson('h1', 'web-1')};
  }

  String? selection;

  @override
  String? terminalSelectionText(int id) => selection;
}

/// Each connection gets its own terminal: 101, 102 and so on. The servers all
/// call themselves the same.
class SeveralEngine extends SelectionEngine {
  SeveralEngine() {
    records['hosts'] = {'h1': hostJson('h1', 'web-1'), 'h2': hostJson('h2', 'web-2')};
    records['snippets'] = {'s1': snippetJson('s1', 'Disk', 'df -h')};
  }

  /// What was typed or pasted, after the terminal it went to.
  final typed = <String>[];

  @override
  Stream<SshEvent> sshConnectEvents(int attemptId) {
    connectedSessionId = 100 + attemptId;
    return super.sshConnectEvents(attemptId);
  }

  @override
  Stream<TerminalEvent> terminalEvents(int id) {
    connectedSessionId = id;
    return super.terminalEvents(id);
  }

  @override
  void terminalPaste(int id, String text) => typed.add('$id $text');
}

void main() {
  /// What the system clipboard holds, as the app reads and writes it.
  String? clipboard;

  Future<void> start(WidgetTester tester, SelectionEngine engine) async {
    tester.view.physicalSize = const Size(1400, 1400);
    tester.view.devicePixelRatio = 1;
    addTearDown(tester.view.reset);
    final messenger = tester.binding.defaultBinaryMessenger;
    messenger.setMockMethodCallHandler(SystemChannels.platform, (call) async {
      switch (call.method) {
        case 'Clipboard.getData':
          return {'text': clipboard};
        case 'Clipboard.hasStrings':
          return {'value': clipboard != null};
        case 'Clipboard.setData':
          clipboard = (call.arguments as Map)['text'] as String;
      }
      return null;
    });
    addTearDown(() => messenger.setMockMethodCallHandler(SystemChannels.platform, null));
    await tester.pumpWidget(app(engine));
    await tester.pumpAndSettle();
    await tester.tap(find.byKey(const Key('host-row-h1')));
    await tester.pumpAndSettle();
    expect(find.byType(SessionBody), findsOneWidget);
    if (engine.selection != null) {
      tester.widget<TerminalView>(find.byType(TerminalView)).controller
        ..selectBegin(0, 0, false, TerminalSelectKind.simple)
        ..selectUpdate(3, 0, true);
    }
  }

  Future<void> open(WidgetTester tester, String tab) async {
    await tester.tap(find.text(tab).first);
    await tester.pumpAndSettle();
    expect(find.byType(SessionBody), findsNothing);
  }

  Future<void> edit(WidgetTester tester, String item) async {
    await tester.tap(find.text('Edit').first);
    await tester.pumpAndSettle();
    await tester.tap(find.widgetWithText(MenuItemButton, item));
    await tester.pumpAndSettle();
  }

  String textOf(WidgetTester tester, Finder field) => tester.widget<TextField>(field).controller!.text;

  testWidgets('Ctrl+Shift+V in a text field pastes there, not into the hidden terminal', (tester) async {
    clipboard = 'not-for-the-shell';
    final engine = SelectionEngine();
    await start(tester, engine);
    await open(tester, 'Hosts');
    await addHost(tester);
    final field = find.byType(TextField).first;
    await tester.tap(field);
    await tester.pumpAndSettle();
    await chord(tester, LogicalKeyboardKey.keyV);
    expect(textOf(tester, field), 'not-for-the-shell');
    expect(engine.pasted, isEmpty);
  });

  testWidgets('Ctrl+Shift+V in a dialog over the terminal pastes into the dialog', (tester) async {
    clipboard = 'not-for-the-shell';
    final engine = SelectionEngine();
    await start(tester, engine);
    await chord(tester, LogicalKeyboardKey.keyP);
    final field = find.byKey(const Key('palette-field'));
    expect(field, findsOneWidget);
    await chord(tester, LogicalKeyboardKey.keyV);
    expect(textOf(tester, field), 'not-for-the-shell');
    expect(engine.pasted, isEmpty);
  });

  testWidgets('Edit > Paste goes to the text field in use too', (tester) async {
    clipboard = 'not-for-the-shell';
    final engine = SelectionEngine();
    await start(tester, engine);
    await open(tester, 'Hosts');
    await addHost(tester);
    final field = find.byType(TextField).first;
    await tester.tap(field);
    await tester.pumpAndSettle();
    await edit(tester, 'Paste');
    expect(textOf(tester, field), 'not-for-the-shell');
    expect(engine.pasted, isEmpty);
  });

  testWidgets('with no text field in use, a terminal that is not on screen gets nothing', (tester) async {
    clipboard = 'not-for-the-shell';
    final engine = SelectionEngine()..selection = 'from the terminal';
    await start(tester, engine);
    await open(tester, 'Settings');
    await chord(tester, LogicalKeyboardKey.keyV);
    await edit(tester, 'Paste');
    await chord(tester, LogicalKeyboardKey.keyC);
    await edit(tester, 'Copy');
    expect(engine.pasted, isEmpty);
    expect(clipboard, 'not-for-the-shell');
  });

  testWidgets('a sheet over the terminal keeps the menu out of it', (tester) async {
    clipboard = 'not-for-the-shell';
    final engine = SelectionEngine()..selection = 'from the terminal';
    engine.records['hosts'] = {
      'h1': hostJson('h1', 'web-1').replaceFirst(
        '"port_forwards":[]',
        '"port_forwards":[{"kind":"local","bind_host":"","bind_port":8080,"target_host":"db","target_port":5432,"auto":true}]',
      ),
    };
    await start(tester, engine);
    for (final sheet in ['Port forwards', 'Snippets']) {
      await tester.tap(find.byTooltip(sheet));
      await tester.pumpAndSettle();
      expect(find.byType(BottomSheet), findsOneWidget);
      // With nothing in the sheet being typed in.
      primaryFocus?.unfocus();
      await tester.pumpAndSettle();
      await chord(tester, LogicalKeyboardKey.keyV);
      await chord(tester, LogicalKeyboardKey.keyC);
      expect(engine.pasted, isEmpty, reason: sheet);
      expect(clipboard, 'not-for-the-shell', reason: sheet);
      Navigator.of(tester.element(find.byType(BottomSheet))).pop();
      await tester.pumpAndSettle();
    }
    await edit(tester, 'Paste');
    expect(engine.pasted, ['not-for-the-shell'], reason: 'on screen again');
  });

  testWidgets('Copy in a text field copies its selection, not the terminal\'s', (tester) async {
    clipboard = 'old';
    final engine = SelectionEngine()..selection = 'from the terminal';
    await start(tester, engine);
    await open(tester, 'Hosts');
    await addHost(tester);
    final field = find.byType(TextField).first;
    await tester.enterText(field, 'web-2');
    tester.widget<TextField>(field).controller!.selection = const TextSelection(baseOffset: 0, extentOffset: 5);
    await tester.pumpAndSettle();
    await chord(tester, LogicalKeyboardKey.keyC);
    expect(clipboard, 'web-2');
  });

  testWidgets('the menu still copies from and pastes into the terminal on screen', (tester) async {
    clipboard = 'uptime';
    final engine = SelectionEngine()..selection = 'from the terminal';
    await start(tester, engine);
    await edit(tester, 'Paste');
    expect(engine.pasted, ['uptime']);
    await edit(tester, 'Copy');
    expect(clipboard, 'from the terminal');
  });

  group('a snippet from the command palette', () {
    /// Open the palette and look for the snippet.
    Future<Finder> lookUp(WidgetTester tester) async {
      await chord(tester, LogicalKeyboardKey.keyP);
      await tester.enterText(find.byKey(const Key('palette-field')), 'disk');
      await tester.pumpAndSettle();
      return find.byKey(const Key('palette-snippet-s1'));
    }

    /// Connect to the second host too, which puts it in front.
    Future<void> both(WidgetTester tester, SeveralEngine engine) async {
      await start(tester, engine);
      await open(tester, 'Hosts');
      await tester.tap(find.byKey(const Key('host-row-h2')));
      await tester.pumpAndSettle();
      expect(tester.widget<SessionBody>(find.byType(SessionBody)).entry.label, 'web-2');
    }

    testWidgets('names the session on screen and runs there', (tester) async {
      final engine = SeveralEngine();
      await both(tester, engine);
      final item = await lookUp(tester);
      expect(find.text('Run snippet Disk in web-2'), findsOneWidget);
      await tester.tap(item);
      await tester.pumpAndSettle();
      expect(engine.typed, ['102 df -h']);
    });

    testWidgets('asks which session when none is on screen, by the hosts\' own names', (tester) async {
      final engine = SeveralEngine();
      await both(tester, engine);
      await open(tester, 'Keys');
      final item = await lookUp(tester);
      expect(find.text('Run snippet Disk…'), findsOneWidget);
      await tester.tap(item);
      await tester.pumpAndSettle();
      expect(engine.typed, isEmpty);
      final dialog = find.byType(SimpleDialog);
      expect(find.descendant(of: dialog, matching: find.text('web-1')), findsOneWidget);
      expect(find.descendant(of: dialog, matching: find.text('web-2')), findsOneWidget);
      // The other tab is in front; the one that was picked takes its place.
      await tester.tap(find.descendant(of: dialog, matching: find.text('web-1')));
      await tester.pumpAndSettle();
      expect(engine.typed, ['101 df -h']);
      expect(tester.widget<SessionBody>(find.byType(SessionBody)).entry.label, 'web-1');
    });

    testWidgets('still asks when only one session is left by the time it is picked', (tester) async {
      final engine = SeveralEngine();
      await both(tester, engine);
      await open(tester, 'Keys');
      final item = await lookUp(tester);
      expect(find.text('Run snippet Disk…'), findsOneWidget);
      final container = ProviderScope.containerOf(tester.element(find.byKey(const Key('palette-field'))));
      final sessions = container.read(sessionManagerProvider);
      container.read(sessionManagerProvider.notifier).close(sessions.singleWhere((e) => e.label == 'web-2').id);
      await tester.pumpAndSettle();
      await tester.tap(item);
      await tester.pumpAndSettle();
      expect(engine.typed, isEmpty);
      await tester.tap(find.descendant(of: find.byType(SimpleDialog), matching: find.text('web-1')));
      await tester.pumpAndSettle();
      expect(engine.typed, ['101 df -h']);
    });

    testWidgets('names the only session, and shows it once it has run', (tester) async {
      final engine = SeveralEngine();
      await start(tester, engine);
      await open(tester, 'Hosts');
      final item = await lookUp(tester);
      expect(find.text('Run snippet Disk in web-1'), findsOneWidget);
      await tester.tap(item);
      await tester.pumpAndSettle();
      expect(engine.typed, ['101 df -h']);
      expect(find.byType(SessionBody), findsOneWidget);
    });
  });

  testWidgets('a snippet run from the Snippets tab brings its session to the front, whichever tab was', (tester) async {
    final engine = SeveralEngine();
    await start(tester, engine);
    await open(tester, 'Hosts');
    await tester.tap(find.byKey(const Key('host-row-h2')));
    await tester.pumpAndSettle();
    // The address says web-2 while web-1's tab is in front.
    await chord(tester, LogicalKeyboardKey.tab, shift: false);
    expect(tester.widget<SessionBody>(find.byType(SessionBody)).entry.label, 'web-1');
    await open(tester, 'Snippets');
    await tester.tap(find.text('Disk'));
    await tester.pumpAndSettle();
    await tester.tap(find.descendant(of: find.byType(SimpleDialog), matching: find.text('web-2')));
    await tester.pumpAndSettle();
    expect(engine.typed, ['102 df -h']);
    expect(tester.widget<SessionBody>(find.byType(SessionBody)).entry.label, 'web-2');
  });

  testWidgets('Session > Snippets shows the session before it offers any', (tester) async {
    await start(tester, SeveralEngine());
    await open(tester, 'Hosts');
    await tester.tap(find.text('Session').first);
    await tester.pumpAndSettle();
    await tester.tap(find.widgetWithText(MenuItemButton, 'Snippets…'));
    await tester.pumpAndSettle();
    expect(find.byKey(const Key('drawer-snippet-s1')), findsOneWidget);
    expect(find.byType(SessionBody), findsOneWidget);
  });

  testWidgets('Ctrl+Shift+W closes only a pane that can be seen', (tester) async {
    final engine = SelectionEngine();
    await start(tester, engine);
    await open(tester, 'Settings');
    await chord(tester, LogicalKeyboardKey.keyW);
    await tester.pumpAndSettle();
    expect(find.byType(SessionBody), findsOneWidget, reason: 'shown, not closed');

    await tester.tap(find.byTooltip('Snippets'));
    await tester.pumpAndSettle();
    expect(find.byType(BottomSheet), findsOneWidget);
    await chord(tester, LogicalKeyboardKey.keyW);
    await tester.pumpAndSettle();
    expect(find.byType(SessionBody), findsOneWidget, reason: 'under a sheet');
    Navigator.of(tester.element(find.byType(BottomSheet))).pop();
    await tester.pumpAndSettle();

    await chord(tester, LogicalKeyboardKey.keyW);
    await tester.pumpAndSettle();
    expect(find.byType(SessionBody), findsNothing);
  });

  testWidgets('quitting asks first while a session is open', (tester) async {
    var quits = 0;
    final exitApp = DesktopActions.exitApp;
    DesktopActions.exitApp = () => quits++;
    addTearDown(() => DesktopActions.exitApp = exitApp);
    final engine = SelectionEngine();
    await start(tester, engine);
    await chord(tester, LogicalKeyboardKey.keyQ);
    await chord(tester, LogicalKeyboardKey.keyQ);
    await tester.pumpAndSettle();
    expect(find.text('One session is still open. Quitting ends it.'), findsOneWidget, reason: 'asked once');
    await tester.tap(find.text('Cancel'));
    await tester.pumpAndSettle();
    expect(find.byType(SessionBody), findsOneWidget);
    expect(quits, 0);

    await chord(tester, LogicalKeyboardKey.keyQ);
    await tester.pumpAndSettle();
    await tester.sendKeyEvent(LogicalKeyboardKey.enter);
    await tester.pumpAndSettle();
    expect(quits, 1);
    expect(find.byType(SessionBody), findsNothing);

    await chord(tester, LogicalKeyboardKey.keyQ);
    await tester.pumpAndSettle();
    expect(quits, 2, reason: 'nothing to ask about');
  });

  testWidgets('in a narrow window on a Mac the menus are for the session that fills it', (tester) async {
    debugDefaultTargetPlatformOverride = TargetPlatform.macOS;
    final engine = SeveralEngine();
    await start(tester, engine);
    await open(tester, 'Hosts');
    await tester.tap(find.byKey(const Key('host-row-h2')));
    await tester.pumpAndSettle();
    // The workspace's focused pane has the second session; the first fills
    // the narrow window.
    tester.view.physicalSize = const Size(800, 1400);
    await tester.pumpAndSettle();
    final container = ProviderScope.containerOf(tester.element(find.byType(SessionBody)));
    final [first, second] = container.read(sessionManagerProvider);
    GoRouter.of(tester.element(find.byType(SessionBody))).go('/sessions/${first.id}');
    await tester.pumpAndSettle();
    await chord(tester, LogicalKeyboardKey.keyW);
    await tester.pumpAndSettle();
    expect(container.read(sessionManagerProvider), [second]);
    await tester.pumpWidget(const SizedBox());
    debugDefaultTargetPlatformOverride = null;
  });
}
