package com.al1s.terminal.protocol

import org.junit.Assert.assertEquals
import org.junit.Assert.assertNull
import org.junit.Test

class PlatformNetworkTest {
    @Test fun localHostnameUsesTheCurrentLanWhenTheNetworkChanges() {
        var current = "wifi-before-renewal"
        val active = { current }
        val unusedFallback: () -> List<String> = { error("An active LAN is already available") }

        assertEquals(current, localPlatformLink("YUKARI.local", active, unusedFallback) { it.startsWith("wifi") })
        current = "wifi-after-renewal"
        assertEquals(current, localPlatformLink("YUKARI.local", active, unusedFallback) { it.startsWith("wifi") })
    }

    @Test fun localHostnameCanResolveOnWifiWhenTheDefaultConnectionIsNotLocal() {
        val isLocal: (String) -> Boolean = { it == "wifi" || it == "ethernet" }
        assertEquals("wifi", localPlatformLink("yukari.local", { "vpn" }, { listOf("vpn", "wifi") }, isLocal))
        assertNull(localPlatformLink("yukari.local", { "mobile" }, { listOf("mobile") }, isLocal))
        assertNull(localPlatformLink("yukari.local", { "vpn" }, { listOf("wifi", "ethernet") }, isLocal))
    }

    @Test fun ipAndRegularDnsNamesKeepTheSystemsNormalRouting() {
        val unexpectedLookup: () -> String? = { error("Expected the normal system connection") }
        for (host in listOf("192.168.5.6", "yukari.home.arpa", "api.example.org")) {
            assertNull(localPlatformLink(host, unexpectedLookup, { emptyList() }) { true })
        }
    }
}
