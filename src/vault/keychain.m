#import <Foundation/Foundation.h>
#import <Security/Security.h>

static NSMutableDictionary *sessionQuery(void) {
    NSMutableDictionary *query = [@{
        (__bridge id)kSecClass: (__bridge id)kSecClassGenericPassword,
        (__bridge id)kSecAttrService: @"app.cloudstorage.gui",
        (__bridge id)kSecAttrAccount: @"session",
        (__bridge id)kSecAttrSynchronizable: @NO,
    } mutableCopy];
#if TARGET_OS_OSX
    if (@available(macOS 10.15, *)) {
        query[(__bridge id)kSecUseDataProtectionKeychain] = @YES;
    } else {
        return nil;
    }
#endif
    return query;
}

// 0 = success, 1 = no item, -1 = inaccessible. Never present authentication
// UI on startup or treat an interaction error as an absent credential.
int cloud_session_load(void **bytes, size_t *length) {
    @autoreleasepool {
        NSMutableDictionary *query = sessionQuery();
        if (!query) return -1;
        query[(__bridge id)kSecReturnData] = @YES;
        query[(__bridge id)kSecUseAuthenticationUI] = (__bridge id)kSecUseAuthenticationUIFail;
        CFTypeRef result = NULL;
        OSStatus status = SecItemCopyMatching((__bridge CFDictionaryRef)query, &result);
        if (status == errSecItemNotFound) return 1;
        if (status != errSecSuccess) return -1;
        NSData *data = CFBridgingRelease(result);
        *length = data.length;
        *bytes = malloc(MAX(data.length, 1));
        if (!*bytes) return -1;
        [data getBytes:*bytes length:data.length];
        return 0;
    }
}

int cloud_session_store(const void *bytes, size_t length) {
    @autoreleasepool {
        NSMutableDictionary *query = sessionQuery();
        if (!query) return -1;
        NSDictionary *attributes = @{
            (__bridge id)kSecAttrAccessible: (__bridge id)kSecAttrAccessibleWhenUnlockedThisDeviceOnly,
            (__bridge id)kSecValueData: [NSData dataWithBytes:bytes length:length],
        };
        OSStatus status = SecItemUpdate((__bridge CFDictionaryRef)query, (__bridge CFDictionaryRef)attributes);
        if (status == errSecItemNotFound) {
            [query addEntriesFromDictionary:attributes];
            status = SecItemAdd((__bridge CFDictionaryRef)query, NULL);
        }
        return status == errSecSuccess ? 0 : -1;
    }
}

int cloud_session_remove(void) {
    @autoreleasepool {
        NSDictionary *query = sessionQuery();
        if (!query) return -1;
        OSStatus status = SecItemDelete((__bridge CFDictionaryRef)query);
        return status == errSecSuccess || status == errSecItemNotFound ? 0 : -1;
    }
}
