import 'package:flutter_test/flutter_test.dart';
import 'package:promptly/core/engine/engine.dart';
import 'package:promptly/features/terminal/terminal_controller.dart';

import 'widget_test.dart';

/// Keeps one selection as the engine does: a search match is one too, and
/// goes with the search unless something was selected by hand since.
class _Selecting extends FakeEngine {
  String? _text;
  bool _match = false;

  @override
  void terminalSelectBegin(int id, int col, int line, bool sideRight, TerminalSelectKind kind) {
    _match = false;
    _text = null;
  }

  @override
  void terminalSelectUpdate(int id, int col, int line, bool sideRight) => _text = 'by hand';

  @override
  String? terminalSelectionText(int id) => _text;

  @override
  void terminalSearchSet(int id, String? query) {
    super.terminalSearchSet(id, query);
    if (_match) _text = null;
    _match = false;
  }

  @override
  TerminalSearchHit? terminalSearchStep(int id, bool backward) {
    _match = true;
    _text = 'match';
    return super.terminalSearchStep(id, backward);
  }
}

void main() {
  test('text selected by hand during a search can still be copied after it', () {
    final c = TerminalController(engine: _Selecting(), id: 1, label: 'test');
    c.searchSet('match');
    c.searchStep(backward: true);
    expect(c.selectionText(), 'match');
    c.selectBegin(0, 0, false, TerminalSelectKind.simple);
    c.selectUpdate(3, 0, true);
    c.searchSet(null);
    expect(c.selectionText(), 'by hand');

    c.searchSet('match');
    c.searchStep(backward: true);
    c.searchSet(null);
    expect(c.selectionText(), isNull, reason: 'the match goes with the search');
  });
}
