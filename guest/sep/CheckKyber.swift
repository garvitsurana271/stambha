// Run with swift CheckKyber.swift on the 26B131 guest. Temporary keys only.
// Security's legacy Kyber identifier is 109. CryptoKit.MLKEM1024 uses a
// different AKS constructor. Never print keys or their opaque references.
import Foundation
import Security

let attributes: [CFString: Any] = [
    kSecAttrKeyType: "109",
    kSecAttrKeySizeInBits: 1024,
    kSecAttrTokenID: kSecAttrTokenIDSecureEnclave,
    kSecAttrIsPermanent: false,
    kSecAttrAccessible: "dk",
]
guard let key = SecKeyCreateRandomKey(attributes as CFDictionary, nil),
      let pub = SecKeyCopyPublicKey(key),
      let data = SecKeyCopyExternalRepresentation(pub, nil) else {
    print("creation or public export failed")
    exit(1)
}
let size = CFDataGetLength(data)
print("Kyber1024 public bytes", size)
if size != 1568 { exit(1) }
