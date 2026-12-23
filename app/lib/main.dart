import 'package:material_ui/material_ui.dart';
import 'package:flutter_riverpod/flutter_riverpod.dart';
import 'package:path_provider/path_provider.dart';

import 'app.dart';
import 'core/device_key.dart';
import 'core/licences.dart';
import 'features/lock/key_refused_app.dart';
import 'src/rust/api/engine.dart' as rust;
import 'src/rust/api/store.dart' as rust_store;
import 'src/rust/frb_generated.dart';

Future<void> main() async {
  WidgetsFlutterBinding.ensureInitialized();
  // The terminal font's and the engine's libraries' licences, shown with
  // every other one under About.
  registerLicences();
  // Loads the Rust engine (libpromptly_api) built by cargokit alongside the app.
  await RustLib.init();
  try {
    final dir = await getApplicationSupportDirectory();
    rust.setDataDir(path: dir.path);
  } catch (_) {
    // The engine falls back to a per-platform default.
  }
  // Where the engine will really open the database: an override or the
  // fallback can put it somewhere other than the folder just set.
  final dataDir = rust.engineDataDir();
  final key = await loadDeviceKey(dataDir: dataDir);
  if (key is DeviceKeyRefused) {
    // An empty app would look as if everything were gone. This can only be
    // asked again before the engine opens the database.
    runApp(
      KeyRefusedApp(
        tryAgain: () => loadDeviceKey(dataDir: dataDir),
        startOver: () async {
          await rust_store.startOver();
          return replaceDeviceKey();
        },
        onDone: _start,
      ),
    );
  } else {
    _start(key);
  }
}

/// Tell the engine about the device key, then show the app.
void _start(DeviceKey key) {
  // Before anything touches the local database or saved secrets: the
  // engine will not open the database until it has heard one of these.
  try {
    switch (key) {
      case DeviceKeyReady(:final bytes):
        rust_store.setDeviceKey(key: bytes);
      case DeviceKeyRefused():
        rust_store.setDeviceKeyUnavailable();
      case DeviceKeyNoStorage():
        // Secrets and the database stay unencrypted, and Settings says so.
        rust_store.setNoDeviceKey();
    }
  } catch (_) {
    // The engine opened its stores already; nothing to change.
  }
  runApp(const ProviderScope(child: PromptlyApp()));
}
