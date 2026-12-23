import 'dart:async';

import 'package:flutter_riverpod/flutter_riverpod.dart';
import 'package:material_ui/material_ui.dart';

import '../../core/engine/engine.dart';
import 'device_files.dart';

/// What to do with a download once it is on this device.
enum CopyThen { share, open }

/// Where a finished download is, and what it was fetched for.
typedef HandOn = ({CopyThen then, String path});

Future<void> handOn(DeviceFiles device, HandOn next, {Rect? origin}) => switch (next.then) {
  CopyThen.share => device.share(next.path, origin: origin),
  CopyThen.open => device.open(next.path, origin: origin),
};

/// How one or more copies that were left running ended.
class CopiesEnded {
  const CopiesEnded(this.text, {required this.failed, this.next});

  final String text;
  final bool failed;

  /// For a download that was to be shared or opened.
  final HandOn? next;
}

typedef _Left = ({int session, Set<int> waiting, Map<int, HandOn> after});

/// Copies still running when their Files screen was left. The engine carries
/// on with them. This keeps the file browser they belong to, so that opening
/// Files again shows them, and tells how they ended if nobody does. Its state
/// is the last endings to tell.
class LeftCopies extends Notifier<List<CopiesEnded>> {
  /// By file browser.
  final Map<int, _Left> _left = {};
  Timer? _poll;

  @override
  List<CopiesEnded> build() {
    ref.onDispose(() => _poll?.cancel());
    return const [];
  }

  /// Look after [browser], or close it when there is nothing left to tell:
  /// the screen has shown how the copies in [seen] ended.
  void leave({
    required int session,
    required int browser,
    required Set<int> seen,
    required Map<int, HandOn> after,
  }) {
    try {
      final engine = ref.read(engineProvider);
      final waiting = {
        for (final t in engine.filesTransfers(browser))
          if (!seen.contains(t.id) && !t.cancelled) t.id,
      };
      if (waiting.isEmpty) {
        engine.filesClose(browser);
        return;
      }
      _left[browser] = (session: session, waiting: waiting, after: Map.of(after));
      _poll ??= Timer.periodic(const Duration(seconds: 1), (_) => _check());
    } catch (_) {
      // The browser has gone already.
    }
  }

  /// The browser left with copies running on [session], for a Files screen
  /// to carry on with; null if there is none.
  ({int browser, Map<int, HandOn> after})? takeBack(int session) {
    // What ended since the last look is told rather than taken back.
    if (_left.isNotEmpty) _check();
    for (final MapEntry(key: browser, value: left) in _left.entries) {
      if (left.session != session) continue;
      _forget(browser);
      return (browser: browser, after: left.after);
    }
    return null;
  }

  void _forget(int browser) {
    _left.remove(browser);
    if (_left.isEmpty) {
      _poll?.cancel();
      _poll = null;
    }
  }

  void _check() {
    final engine = ref.read(engineProvider);
    for (final browser in _left.keys.toList()) {
      final left = _left[browser]!;
      try {
        final copies = [
          for (final t in engine.filesTransfers(browser))
            if (left.waiting.contains(t.id)) t,
        ];
        if (copies.any((t) => !t.finished)) continue;
        engine.filesClose(browser);
        final ended = [
          for (final t in copies)
            if (!t.cancelled) t,
        ];
        // A little later: a screen being built may have asked.
        if (ended.isNotEmpty) {
          Timer.run(() {
            if (ref.mounted) state = _endings(ended, left.after);
          });
        }
      } catch (_) {
        // The browser has gone, and its copies with it.
      }
      _forget(browser);
    }
  }

  /// What went wrong first, then the rest. Each download that was to be
  /// shared or opened has a notice of its own, with a button for that.
  static List<CopiesEnded> _endings(List<FileTransfer> copies, Map<int, HandOn> after) {
    final failed = [
      for (final t in copies)
        if (t.error != null) t,
    ];
    final waiting = [
      for (final t in copies)
        if (t.error == null && after.containsKey(t.id)) t,
    ];
    final copied = copies.length - failed.length - waiting.length;
    CopiesEnded done(FileTransfer t) =>
        CopiesEnded('${t.name} is ${t.upload ? 'uploaded' : 'downloaded'}.', failed: false, next: after[t.id]);
    return [
      if (failed.isNotEmpty)
        CopiesEnded(
          copies.length == 1
              ? '${failed.first.name} was not ${failed.first.upload ? 'uploaded' : 'downloaded'}: ${failed.first.error}'
              : '${failed.length} of ${copies.length} files were not copied. ${failed.first.name}: ${failed.first.error}',
          failed: true,
        )
      else if (copied == 1)
        done(copies.firstWhere((t) => !after.containsKey(t.id)))
      else if (copied > 1)
        CopiesEnded('$copied files are copied.', failed: false),
      for (final t in waiting) done(t),
    ];
  }
}

final leftCopiesProvider = NotifierProvider<LeftCopies, List<CopiesEnded>>(LeftCopies.new);

/// Says on any screen how copies left running have ended.
class LeftCopiesNotice extends ConsumerWidget {
  const LeftCopiesNotice({super.key, required this.child});

  final Widget child;

  @override
  Widget build(BuildContext context, WidgetRef ref) {
    // Several wait for each other, so none is missed.
    ref.listen(leftCopiesProvider, (_, endings) {
      for (final ended in endings) {
        ScaffoldMessenger.maybeOf(context)?.showSnackBar(_notice(context, ref, ended));
      }
    });
    return child;
  }

  SnackBar _notice(BuildContext context, WidgetRef ref, CopiesEnded ended) {
    final next = ended.next;
    return SnackBar(
      content: Text(ended.text),
      duration: Duration(seconds: ended.failed || next != null ? 10 : 4),
      persist: false,
      action: next == null
          ? null
          : SnackBarAction(
              label: next.then == CopyThen.share ? 'Share' : 'Open',
              onPressed: () async {
                try {
                  final box = context.findRenderObject() as RenderBox?;
                  await handOn(
                    ref.read(deviceFilesProvider),
                    next,
                    origin: box == null ? null : Offset.zero & box.size,
                  );
                } catch (e) {
                  if (context.mounted) {
                    ScaffoldMessenger.maybeOf(context)?.showSnackBar(SnackBar(content: Text('$e')));
                  }
                }
              },
            ),
    );
  }
}
