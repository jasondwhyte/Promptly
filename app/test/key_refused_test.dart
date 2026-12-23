import 'dart:async';

import 'package:flutter/foundation.dart';
import 'package:flutter/services.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:material_ui/material_ui.dart';
import 'package:promptly/core/device_key.dart';
import 'package:promptly/features/lock/key_refused_app.dart';

void main() {
  testWidgets('on Android a key that cannot be read is never deleted by the plugin', (tester) async {
    const channel = MethodChannel('plugins.it_nomads.com/flutter_secure_storage');
    final calls = <MethodCall>[];
    tester.binding.defaultBinaryMessenger.setMockMethodCallHandler(channel, (call) async {
      calls.add(call);
      throw PlatformException(code: 'error', message: 'Keystore operation failed');
    });
    addTearDown(() => tester.binding.defaultBinaryMessenger.setMockMethodCallHandler(channel, null));
    debugDefaultTargetPlatformOverride = TargetPlatform.android;
    try {
      expect(await loadDeviceKey(linux: false), isA<DeviceKeyRefused>());
    } finally {
      debugDefaultTargetPlatformOverride = null;
    }
    expect(calls.map((c) => c.method), ['read'], reason: 'and no new key is made over it');
    expect((calls.single.arguments as Map)['options'], containsPair('resetOnError', 'false'));
  });

  group('when the key was refused at the start', () {
    final ready = DeviceKeyReady(Uint8List(32));

    testWidgets('trying again starts the app once the key is there', (tester) async {
      final answers = [const DeviceKeyRefused(), ready];
      final started = <DeviceKey>[];
      await tester.pumpWidget(KeyRefusedApp(tryAgain: () async => answers.removeAt(0), onDone: started.add));
      await tester.pumpAndSettle();
      expect(find.textContaining('Nothing has been deleted'), findsOneWidget);

      await tester.tap(find.byKey(const Key('key-try-again')));
      await tester.pumpAndSettle();
      expect(started, isEmpty);
      expect(find.textContaining("still doesn't give out the key"), findsOneWidget);

      await tester.tap(find.byKey(const Key('key-try-again')));
      await tester.pumpAndSettle();
      expect(started, [ready]);
    });

    testWidgets('going on without it is a choice, not offered while asking', (tester) async {
      final asked = Completer<DeviceKey>();
      final started = <DeviceKey>[];
      await tester.pumpWidget(KeyRefusedApp(tryAgain: () => asked.future, onDone: started.add));
      await tester.pumpAndSettle();
      expect(find.textContaining('lost when Promptly closes'), findsOneWidget);
      await tester.tap(find.byKey(const Key('key-try-again')));
      await tester.pump();
      await tester.tap(find.byKey(const Key('key-continue')));
      expect(started, isEmpty);
      asked.complete(const DeviceKeyRefused());
      await tester.pumpAndSettle();
      await tester.tap(find.byKey(const Key('key-continue')));
      expect(started.single, isA<DeviceKeyRefused>());
    });

    testWidgets('it fits a small phone with large text', (tester) async {
      tester.view.physicalSize = const Size(320, 480);
      tester.view.devicePixelRatio = 1;
      tester.platformDispatcher.textScaleFactorTestValue = 2;
      addTearDown(tester.view.reset);
      addTearDown(tester.platformDispatcher.clearTextScaleFactorTestValue);
      await tester.pumpWidget(KeyRefusedApp(tryAgain: () async => ready, onDone: (_) {}));
      await tester.pumpAndSettle();
      await tester.ensureVisible(find.byKey(const Key('key-continue')));
      // An overflow would have failed the test.
    });
  });
}
