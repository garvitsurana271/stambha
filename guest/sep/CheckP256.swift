// Run as a logged-in user with 'swift CheckP256.swift'. The opaque
// reference never leaves this process. No account or persistent key needed.
import CryptoKit
import Foundation
import Security

typealias Key = SecureEnclave.P256.Signing.PrivateKey

func check(_ flags: SecAccessControlCreateFlags) throws -> Bool {
    guard let acl = SecAccessControlCreateWithFlags(
        nil, kSecAttrAccessibleAfterFirstUnlockThisDeviceOnly, flags, nil
    ) else { return false }
    let key = try Key(accessControl: acl)
    print("created")
    let message = Data([1])
    let signature = try key.signature(for: message)
    guard key.publicKey.isValidSignature(signature, for: message),
          !key.publicKey.isValidSignature(signature, for: Data([2])) else { return false }
    print("signed")
    let reopened = try Key(dataRepresentation: key.dataRepresentation)
    let next = try reopened.signature(for: message)
    return key.publicKey.isValidSignature(next, for: message)
}

var failed = false
print("available", SecureEnclave.isAvailable)
for flags: SecAccessControlCreateFlags in [[], .privateKeyUsage] {
    print(flags.isEmpty ? "default" : "privateKeyUsage")
    do {
        let valid = try check(flags)
        print("verified after reopen", valid)
        if !valid { failed = true }
    } catch {
        let failure = error as NSError
        print(failure.domain, failure.code)
        failed = true
    }
}
if failed { exit(1) }
