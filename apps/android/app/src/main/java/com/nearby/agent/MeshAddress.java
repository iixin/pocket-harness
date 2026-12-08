package com.nearby.agent;

import java.net.Inet4Address;
import java.net.InetAddress;
import java.net.InterfaceAddress;
import java.net.NetworkInterface;
import java.util.Enumeration;

/**
 * EasyTier ("mesh") transport helpers. The port lives here so the app, the
 * agent config and the desktop discovery scanner all agree on one constant.
 */
final class MeshAddress {
    /** Fixed mesh port. Mirrors `DEFAULT_MESH_PORT` in the Rust config crate. */
    static final int PORT = 17873;

    private static final String EASYTIER_INTERFACE = "tun1";
    private static final String EASYTIER_PREFIX = "10.144.0.";

    private MeshAddress() {}

    /**
     * Address the mesh listener should bind. Prefers the EasyTier interface
     * (`tun1`), then any IPv4 inside 10.144.0.0/24, and finally returns "" so
     * Rust falls back to 0.0.0.0 (the source whitelist still applies).
     */
    static String detectBind() {
        String fallback = "";
        try {
            Enumeration<NetworkInterface> interfaces = NetworkInterface.getNetworkInterfaces();
            if (interfaces == null) {
                return "";
            }
            while (interfaces.hasMoreElements()) {
                NetworkInterface network = interfaces.nextElement();
                if (!network.isUp()) {
                    continue;
                }
                for (InterfaceAddress entry : network.getInterfaceAddresses()) {
                    InetAddress address = entry.getAddress();
                    if (!(address instanceof Inet4Address) || address.isLoopbackAddress()) {
                        continue;
                    }
                    String text = address.getHostAddress();
                    if (EASYTIER_INTERFACE.equals(network.getName())) {
                        return text;
                    }
                    if (fallback.isEmpty() && text.startsWith(EASYTIER_PREFIX)) {
                        fallback = text;
                    }
                }
            }
        } catch (Exception ignored) {
            // Treat an unreadable interface table as "no EasyTier address".
        }
        return fallback;
    }
}
