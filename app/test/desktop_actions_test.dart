import 'package:flutter/services.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:material_ui/material_ui.dart';
import 'package:promptly/core/engine/engine.dart';
import 'package:promptly/features/sessions/session_body.dart';
import 'package:promptly/features/terminal/terminal_view.dart';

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
}
