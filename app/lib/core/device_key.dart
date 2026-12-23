import 'dart:convert';
import 'dart:io';
import 'dart:math';
import 'dart:typed_data';

import 'package:flutter_secure_storage/flutter_secure_storage.dart';

/// Where the device key is kept: one value, read and written whole.
abstract class KeySlot {
  Future<String?> read();
  Future<void> write(String value);

  /// Write [value] over whatever is there, also what can't be read.
  Future<void> replace(String value);

  Future<void> clear();
}

/// The platform's secure storage: Keychain, Keystore, Credential Manager or
/// the Secret Service.
class SecureStorageSlot implements KeySlot {
  const SecureStorageSlot() : _name = 'promptly-device-key';

  /// Beside the real one, to find out whether the storage keeps a key.
  const SecureStorageSlot.trial() : _name = 'promptly-device-key-trial';

  final String _name;

  // The legacy login keychain on macOS: the data protection keychain needs a
  // provisioning profile, which an unsigned build does not have.
  //
  // On Android the plugin answers a read that fails by deleting what it
  // could not read, unless told not to. The key it would delete is the only
  // one that opens the database, and the next read may well work.
  static const _storage = FlutterSecureStorage(
    aOptions: AndroidOptions(resetOnError: false),
    mOptions: MacOsOptions(usesDataProtectionKeychain: false),
  );

  @override
  Future<String?> read() => _storage.read(key: _name);

  @override
  Future<void> write(String value) => _storage.write(key: _name, value: value);

  @override
  Future<void> replace(String value) async {
    // Here the old value is given up, so on Android the plugin may clear a
    // storage whose own key is gone, which is the only way to use it again.
    const android = AndroidOptions(resetOnError: true);
    try {
      await _storage.delete(key: _name, aOptions: android);
    } catch (_) {
      // Then writing over it may still work.
    }
    await _storage.write(key: _name, value: value, aOptions: android);
  }

  @override
  Future<void> clear() => _storage.delete(key: _name);
}

/// What became of the device key at startup.
sealed class DeviceKey {
  const DeviceKey();
}

/// The key, made now or read back.
class DeviceKeyReady extends DeviceKey {
  const DeviceKeyReady(this.bytes);
  final Uint8List bytes;
}

/// No secure storage to keep a key in: a Linux desktop with no keyring.
/// Secrets stay owner-only plain files and the database is not encrypted.
class DeviceKeyNoStorage extends DeviceKey {
  const DeviceKeyNoStorage();
}

/// The secure storage is there but would not give up the key: denied,
/// locked or damaged. Secrets are neither read nor written. Asking again
/// can work, so the start-up offers to before going on without.
class DeviceKeyRefused extends DeviceKey {
  const DeviceKeyRefused();
}

/// The key that encrypts saved passwords, private keys, the vault key and
/// the local database on disk, made once per device and kept in [slot].
///
/// Only on Linux does a failure mean there is no secure storage at all;
/// anywhere else, and for a stored key that is not a key, it means the
/// storage refused, and a new key must not be made over the old one.
///
/// A storage that finds no key, or fails, while [dataDir] already holds a
/// database encrypted with one has lost or hidden it (a dismissed keyring
/// prompt, another keyring), so that is refused too: a new key, or none,
/// would set the database aside and the app would start empty.
///
/// If starting over stopped halfway, with the old database set aside and no
/// new one begun, a new key can be made, but going on with none is refused.
Future<DeviceKey> loadDeviceKey({KeySlot slot = const SecureStorageSlot(), bool? linux, String? dataDir}) async {
  final sealed = dataDir != null && hasEncryptedDatabase(dataDir);
  final hadKey = sealed || (dataDir != null && _onlySetAside(dataDir));
  final noStorage = (linux ?? Platform.isLinux) && !hadKey ? const DeviceKeyNoStorage() : const DeviceKeyRefused();
  String? existing;
  try {
    existing = await slot.read();
  } catch (_) {
    return noStorage;
  }
  if (existing != null) {
    try {
      final key = base64Decode(existing);
      if (key.length == 32) return DeviceKeyReady(key);
    } on FormatException {
      // Falls through: a damaged key.
    }
    return const DeviceKeyRefused();
  }
  if (sealed) return const DeviceKeyRefused();
  return _makeKey(slot, slot.write, noStorage);
}

/// Start over with a new key in [slot], once the old one is lost for good.
/// [putAside] moves what the old one encrypted out of the way.
///
/// The storage first has to keep a key in [trial]. If it doesn't, nothing is
/// moved or written over and this is refused, on Linux too: someone who had
/// their data encrypted must not go on without it unasked. If the storage
/// fails only after that, [loadDeviceKey] sees to it.
Future<DeviceKey> startOverWithNewKey(
  Future<void> Function() putAside, {
  KeySlot slot = const SecureStorageSlot(),
  KeySlot trial = const SecureStorageSlot.trial(),
}) async {
  const refused = DeviceKeyRefused();
  if (await _makeKey(trial, trial.replace, refused) is! DeviceKeyReady) return refused;
  try {
    await trial.clear();
  } catch (_) {
    // It opens nothing, so it may stay.
  }
  await putAside();
  return _makeKey(slot, slot.replace, refused);
}

Future<DeviceKey> _makeKey(KeySlot slot, Future<void> Function(String) write, DeviceKey noStorage) async {
  final rnd = Random.secure();
  final key = Uint8List.fromList(List.generate(32, (_) => rnd.nextInt(256)));
  final encoded = base64Encode(key);
  try {
    await write(encoded);
    // Some stores report success without keeping the value; a key that is
    // not there next launch would lock every secret away.
    if (await slot.read() != encoded) return noStorage;
  } catch (_) {
    return noStorage;
  }
  return DeviceKeyReady(key);
}

/// Whether the only database in [dataDir] is one the engine set aside
/// because its key is lost.
bool _onlySetAside(String dataDir) {
  final dir = Directory(dataDir);
  final db = File('$dataDir${Platform.pathSeparator}promptly.db');
  try {
    if (!dir.existsSync() || (db.existsSync() && db.lengthSync() > 0)) return false;
    return dir.listSync().any((e) => e.path.split(Platform.pathSeparator).last.startsWith('promptly.db.unreadable-'));
  } catch (_) {
    return false;
  }
}

/// Whether [dataDir] holds a database encrypted with a device key: one
/// that is there and does not start the way a plain SQLite file does.
bool hasEncryptedDatabase(String dataDir) {
  final file = File('$dataDir${Platform.pathSeparator}promptly.db');
  try {
    if (!file.existsSync() || file.lengthSync() == 0) return false;
    final raf = file.openSync();
    try {
      return utf8.decode(raf.readSync(16), allowMalformed: true) != 'SQLite format 3\u0000';
    } finally {
      raf.closeSync();
    }
  } catch (_) {
    // Unreadable here: the engine will say so when it opens it.
    return false;
  }
}
