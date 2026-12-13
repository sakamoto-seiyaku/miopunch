package org.miocube.onboarding

import android.app.Notification
import android.app.NotificationChannel
import android.app.NotificationManager
import android.app.PendingIntent
import android.content.Context
import android.content.Intent
import android.content.pm.ServiceInfo
import android.net.ConnectivityManager
import android.net.LinkProperties
import android.net.Network
import android.net.NetworkCapabilities
import android.net.NetworkRequest
import android.net.Uri
import android.net.VpnService
import android.os.Build
import android.os.Looper
import android.os.ParcelFileDescriptor
import android.system.Os
import android.system.OsConstants
import org.json.JSONArray
import org.json.JSONObject
import java.net.Inet4Address
import java.net.InetAddress
import java.net.NetworkInterface
import java.util.concurrent.CountDownLatch
import android.util.Log
import java.util.concurrent.TimeUnit

class MioCubeVpnService : VpnService() {
    private var activeLeaseGeneration = 0L

    private fun openApp() = PendingIntent.getActivity(
        this, 0, Intent(this, MioCubeAppActivity::class.java), PendingIntent.FLAG_IMMUTABLE,
    )

    private fun showForeground() {
        getSystemService(NotificationManager::class.java)!!.createNotificationChannel(
            NotificationChannel(CHANNEL, "虚拟组网", NotificationManager.IMPORTANCE_LOW),
        )
        val stop = PendingIntent.getService(
            this, 0, Intent(this, MioCubeVpnService::class.java).setAction(ACTION_STOP)
                .setData(Uri.parse("miocube://vpn/stop/$activeLeaseGeneration"))
                .putExtra(LEASE, activeLeaseGeneration), PendingIntent.FLAG_IMMUTABLE,
        )
        val notification = Notification.Builder(this, CHANNEL)
            .setSmallIcon(android.R.drawable.stat_notify_sync)
            .setContentTitle("MioCube").setContentText("虚拟组网")
            .setContentIntent(openApp()).setOngoing(true)
            .addAction(Notification.Action.Builder(null, "关闭组网", stop).build()).build()
        if (Build.VERSION.SDK_INT >= 34) {
            startForeground(VPN_NOTIFICATION_ID, notification, ServiceInfo.FOREGROUND_SERVICE_TYPE_SPECIAL_USE)
        } else {
            startForeground(VPN_NOTIFICATION_ID, notification)
        }
    }

    override fun onStartCommand(intent: Intent?, flags: Int, startId: Int): Int {
        val generation = intent?.getLongExtra(LEASE, 0) ?: 0
        if (intent?.action == ACTION_STOP) {
            val owned = synchronized(lifecycle) {
                val slot = current
                slot != null && !slot.closing && slot.service === this &&
                    slot.generation == generation && activeLeaseGeneration == generation
            }
            if (owned) NativeAndroidBridge.nativeDisableVpn(generation)
            else if (activeLeaseGeneration == 0L) stopSelfResult(startId)
            return START_NOT_STICKY
        }
        synchronized(lifecycle) {
            val slot = current
            if (slot != null && generation == slot.generation && activeLeaseGeneration == 0L) {
                activeLeaseGeneration = generation
                slot.service = this
                try {
                    // A cancelled startForegroundService request still needs promotion.
                    showForeground()
                } catch (failure: RuntimeException) {
                    Log.w(TAG, "Cannot promote VPN service", failure)
                    slot.closing = true
                }
                slot.ready.countDown()
                if (slot.closing) stopSelfResult(startId)
            } else if (activeLeaseGeneration == 0L) {
                stopSelfResult(startId)
            }
        }
        return START_NOT_STICKY
    }

    override fun onRevoke() {
        val generation = synchronized(lifecycle) {
            val slot = current
            if (slot == null || slot.closing || slot.service !== this ||
                slot.generation != activeLeaseGeneration) return
            slot.closing = true
            slot.generation
        }
        NativeAndroidBridge.nativeOnVpnRevoked(generation)
        stopSelf()
    }

    override fun onDestroy() {
        val slot = synchronized(lifecycle) {
            current?.takeIf { it.service === this && it.generation == activeLeaseGeneration }
        }
        if (slot != null) {
            // Expected retirement is already fenced on the Rust side.
            if (!slot.closing) NativeAndroidBridge.nativeOnVpnDestroyed(slot.generation)
            synchronized(lifecycle) {
                if (current === slot) current = null
                slot.ready.countDown()
                slot.destroyed.countDown()
            }
        }
        super.onDestroy()
    }

    private fun establish(
        slot: Start, mtu: Int, ipv4: String?, ipv6: String?, routesJson: String, pool: String?, sessionName: String,
    ): Int {
        require(mtu == 1280) { "Android VPN requires MTU 1280" }
        val addresses = listOfNotNull(
            ipv4?.takeUnless(String::isBlank)?.let { numericIp(it, OsConstants.AF_INET) },
            ipv6?.takeUnless(String::isBlank)?.let { numericIp(it, OsConstants.AF_INET6) },
        ).toSet()
        require(addresses.isNotEmpty()) { "VPN requires a local address" }

        val builder = Builder().setMtu(mtu).setBlocking(false)
            .setSession(sessionName.ifBlank { "MioCube" }).setConfigureIntent(openApp())
        builder.allowFamily(OsConstants.AF_INET)
        builder.allowFamily(OsConstants.AF_INET6)
        if (Build.VERSION.SDK_INT >= 29) builder.setMetered(false)
        for (ip in addresses) builder.addAddress(ip, ip.address.size * 8)
        val activePool = pool?.let {
            require(it.substringAfter('/', "") == "48") { "Expected active ULA /48" }
            numericIp(it.substringBefore('/'), OsConstants.AF_INET6).address.also { bytes ->
                require(bytes[0] == 0xfd.toByte() && bytes.drop(6).all { it == 0.toByte() })
            }
        }
        val routes = JSONArray(routesJson)
        for (i in 0 until routes.length()) {
            val route = routes.getJSONObject(i)
            val host = route.getString("address")
            val prefix = route.getInt("prefix")
            val v6 = ':' in host
            val ip = numericIp(host, if (v6) OsConstants.AF_INET6 else OsConstants.AF_INET)
            val bytes = ip.address
            val valid = when (route.getString("intent")) {
                "l1_host" -> prefix == (if (v6) 128 else 32)
                "l3_via6_subnet" -> v6 && prefix == 96 && activePool != null &&
                    bytes.take(6) == activePool.take(6) &&
                    bytes[6] == 0x46.toByte() && bytes[7] == 1.toByte() &&
                    bytes.slice(8..11).any { it != 0.toByte() } &&
                    bytes.drop(12).all { it == 0.toByte() }
                else -> false
            }
            require(valid) { "Invalid VPN route intent or prefix" }
            builder.addRoute(ip, prefix)
        }
        check(NativeAndroidBridge.nativeIsVpnMember()) { "VPN requires active membership" }
        // Failure to exclude MioCube must never fall back to an unrestricted builder.
        builder.addDisallowedApplication(packageName)
        synchronized(lifecycle) {
            check(current === slot && !slot.closing) { "VPN stopped" }
            slot.vips = addresses
        }
        val pfd = builder.establish() ?: run {
            onRevoke()
            return -1
        }
        return synchronized(lifecycle) {
            if (current !== slot || slot.closing) {
                pfd.close()
                return@synchronized -1
            }
            // No metadata work after detaching; native owns the primitive result.
            try {
                pfd.detachFd().also { slot.established = true }
            } catch (failure: Exception) {
                pfd.close()
                throw failure
            }
        }
    }

    companion object {
        private const val CHANNEL = "miocube-vpn"
        private const val VPN_NOTIFICATION_ID = 122
        private const val ACTION_STOP = "org.miocube.onboarding.STOP_VPN"
        private const val TAG = "MioCubeVpn"
        private const val LEASE = "vpnLeaseGeneration"
        private val lifecycle = Any()
        @Volatile private var current: Start? = null

        private class Start(val generation: Long) {
            val ready = CountDownLatch(1)
            val destroyed = CountDownLatch(1)
            var service: MioCubeVpnService? = null
            @Volatile var closing = false
            @Volatile var established = false
            @Volatile var vips: Set<InetAddress> = emptySet()
        }

        fun isPrepared(context: Context): Boolean = prepare(context) == null

        private fun numericIp(text: String, family: Int): InetAddress {
            val ip = Os.inet_pton(family, text)
            require(ip != null && (ip is Inet4Address) == (family == OsConstants.AF_INET) &&
                !ip.isAnyLocalAddress && !ip.isLoopbackAddress && !ip.isMulticastAddress &&
                ip.hostAddress != "255.255.255.255") { "Expected a numeric unicast address" }
            return ip
        }

        internal fun reconfigure(
            context: Context, generation: Long, mtu: Int, ipv4: String?, ipv6: String?,
            routesJson: String, pool: String?, sessionName: String,
        ): Int {
            check(Looper.myLooper() != Looper.getMainLooper())
            val token = HostService.workToken()
            val key = "vpn:$generation"
            return try {
                HostService.workProgress(token, key, true)
                val slot = synchronized(lifecycle) {
                    check(generation > 0 && current == null) { "Previous VPN service is still retiring" }
                    val slot = Start(generation)
                    val intent = Intent(context, MioCubeVpnService::class.java).putExtra(LEASE, generation)
                    checkNotNull(context.startForegroundService(intent)) { "VPN service unavailable" }
                    current = slot
                    slot
                }
                check(slot.ready.await(5, TimeUnit.SECONDS) && !slot.closing) { "VPN service did not start" }
                checkNotNull(slot.service).establish(slot, mtu, ipv4, ipv6, routesJson, pool, sessionName)
            } catch (failure: Exception) {
                if (failure is InterruptedException) Thread.currentThread().interrupt()
                Log.w(TAG, "VPN establishment failed", failure)
                -1
            } finally {
                HostService.workProgress(token, key, false)
            }
        }

        internal fun close(generation: Long): Boolean {
            check(Looper.myLooper() != Looper.getMainLooper())
            val slot = synchronized(lifecycle) {
                val slot = current?.takeIf { it.generation == generation } ?: return true
                slot.closing = true
                slot.service?.stopSelf()
                slot
            }
            // A new lease cannot acquire the Service instance until destruction.
            return try {
                slot.destroyed.await(5, TimeUnit.SECONDS)
            } catch (_: InterruptedException) {
                Thread.currentThread().interrupt()
                false
            }
        }

        // Process lifetime, just like NativeAndroidBridge. HostService coalesces
        // changes, which cannot distinguish loss and reuse of the same netId.
        private data class Wifi(val network: Network, val generation: Long)
        private val wifi = mutableMapOf<Long, Wifi>()
        private var wifiEpoch = 0L
        private var observationSequence = 0L

        internal fun observeWifi(context: Context) {
            val cm = checkNotNull(context.getSystemService(ConnectivityManager::class.java))
            val request = NetworkRequest.Builder()
                .addTransportType(NetworkCapabilities.TRANSPORT_WIFI)
                .addCapability(NetworkCapabilities.NET_CAPABILITY_NOT_VPN).build()
            cm.registerNetworkCallback(request, object : ConnectivityManager.NetworkCallback() {
                override fun onAvailable(network: Network) = change(network, true)
                override fun onLost(network: Network) = change(network, false)

                private fun change(network: Network, available: Boolean) {
                    val handle = network.networkHandle
                    val epoch = synchronized(wifi) {
                        wifiEpoch = Math.incrementExact(wifiEpoch)
                        if (available) wifi[handle] = Wifi(network, wifiEpoch)
                        else wifi.remove(handle)
                        wifiEpoch
                    }
                    NativeAndroidBridge.nativeOnWifiChanged(handle, epoch)
                }
            })
        }

        // 0 success, 1 Wi-Fi lost, 2 VPN not ready, 3 access denied, 4 I/O error.
        internal fun bindLanSocket(fd: Int, handle: Long, generation: Long, lease: Long): Int {
            val selected = synchronized(wifi) {
                wifi[handle]?.takeIf { it.generation == generation }
            } ?: return 1
            val slot = current?.takeIf {
                it.generation == lease && it.established && !it.closing
            } ?: return 2
            val service = slot.service ?: return 2
            return try {
                // fromFd duplicates; use closes only the duplicate. Rust owns fd throughout.
                ParcelFileDescriptor.fromFd(fd).use { copy ->
                    selected.network.bindSocket(copy.fileDescriptor)
                    if (!service.protect(copy.fd)) {
                        return if (current !== slot || slot.closing || !isPrepared(service)) 2 else 3
                    }
                }
                when {
                    current !== slot || slot.closing -> 2
                    synchronized(wifi) { wifi[handle] !== selected } -> 1
                    else -> 0
                }
            } catch (_: SecurityException) {
                3
            } catch (failure: Exception) {
                Log.w(TAG, "Cannot bind LAN socket", failure)
                val cause = failure.cause as? android.system.ErrnoException
                when {
                    synchronized(wifi) { wifi[handle] !== selected } -> 1
                    current !== slot || slot.closing -> 2
                    cause?.errno == OsConstants.EACCES || cause?.errno == OsConstants.EPERM -> 3
                    else -> 4
                }
            }
        }

        private fun LinkProperties.hasVip(vips: Set<InetAddress>): Boolean =
            vips.isNotEmpty() && vips.all { vip -> linkAddresses.any { it.address == vip } }

        // Recreate from bytes to remove IPv6 scope IDs before crossing the Rust IpAddr boundary.
        private fun networkAddress(ip: InetAddress, prefix: Int): String {
            val bytes = ip.address
            for (i in bytes.indices) {
                val bits = (prefix - i * 8).coerceIn(0, 8)
                bytes[i] = (bytes[i].toInt() and (0xff shl (8 - bits))).toByte()
            }
            return InetAddress.getByAddress(bytes).hostAddress!!
        }

        private class Sample(val epoch: Long, val revision: Long) {
            val result = java.util.concurrent.CompletableFuture<String>()
        }
        private var revision = 0L
        private var sampling: Sample? = null

        internal fun invalidateInventory() = synchronized(wifi) { revision++ }

        fun readNetworkInventoryJson(context: Context): String {
            var owner = false
            val sample = synchronized(wifi) {
                sampling?.takeIf { it.epoch == wifiEpoch && it.revision == revision }
                    ?: Sample(wifiEpoch, revision).also { sampling = it; owner = true }
            }
            if (!owner) return sample.result.join()
            try {
                return sampleInventory(context).also { sample.result.complete(it) }
            } catch (failure: Throwable) {
                sample.result.completeExceptionally(failure)
                throw failure
            } finally {
                synchronized(wifi) { if (sampling === sample) sampling = null }
            }
        }

        private fun sampleInventory(context: Context): String {
            // Callback and on-demand reads can finish out of order even within one Wi-Fi epoch.
            val (epoch, sequence, networks) = synchronized(wifi) {
                observationSequence = Math.incrementExact(observationSequence)
                Triple(wifiEpoch, observationSequence, wifi.toMap())
            }
            val observation = JSONObject().put("wifi_epoch", epoch).put("sequence", sequence)
            val snapshot = try {
                enumerateNetworks(context, networks)
            } catch (error: Exception) {
                Log.w(TAG, "Network inventory unavailable", error)
                JSONObject.NULL
            }
            return observation.put("snapshot", snapshot).toString()
        }

        @Suppress("DEPRECATION")
        private fun enumerateNetworks(context: Context, networks: Map<Long, Wifi>): JSONObject {
            val cm = checkNotNull(context.getSystemService(ConnectivityManager::class.java))
            val own = current
            val candidates = JSONArray()
            val active = cm.activeNetwork
            val physical = linkedSetOf<String>()
            val overlay = linkedSetOf<Triple<String, String, Int>>()
            val local = linkedSetOf<String>()
            val interfaces = JSONArray()
            var identity: JSONObject? = null
            for (network in cm.allNetworks) {
                val caps = cm.getNetworkCapabilities(network)
                val props = cm.getLinkProperties(network)
                val iface = props?.interfaceName
                if (caps == null || props == null || iface == null) {
                    check(network != active) { "Active network inventory is incomplete" }
                    continue
                }
                val vpn = caps.hasTransport(NetworkCapabilities.TRANSPORT_VPN)
                val isOverlay = vpn || listOf("tailscale", "wireguard", "wg", "utun", "tun", "tap", "zt").any(iface::startsWith)
                val ifindex = runCatching { NetworkInterface.getByName(iface)?.index }
                    .getOrNull()?.takeIf { it > 0 }
                if (vpn && own != null && props.hasVip(own.vips)) {
                    if (own.established && !own.closing && ifindex != null) {
                        identity = JSONObject().put("generation", own.generation)
                            .put("name", iface).put("index", ifindex)
                    }
                    continue
                }
                val notVpn = caps.hasCapability(NetworkCapabilities.NET_CAPABILITY_NOT_VPN)
                val selected = networks[network.networkHandle]?.takeIf {
                    !isOverlay && notVpn && caps.hasTransport(NetworkCapabilities.TRANSPORT_WIFI)
                }
                val addresses = JSONArray()
                fun prefix(ip: InetAddress, length: Int) {
                    if (length <= 0 || ip.isLoopbackAddress || (!isOverlay && !notVpn)) return
                    val base = networkAddress(ip, length)
                    if (isOverlay) overlay.add(Triple(iface, base, length)) else physical.add("$base/$length")
                }
                for (link in props.linkAddresses) {
                    val ip = link.address
                    if (ip.isLoopbackAddress || ip.isAnyLocalAddress || ip.isMulticastAddress) continue
                    val address = networkAddress(ip, ip.address.size * 8)
                    local.add(address)
                    addresses.put(JSONObject().put("ip", address).put("prefix", link.prefixLength))
                    prefix(ip, link.prefixLength)
                    if (selected != null && ifindex != null && ip is Inet4Address &&
                        link.prefixLength > 0 && props.routes.any { route ->
                            route.`interface` == iface && !route.isDefaultRoute &&
                                route.gateway?.isAnyLocalAddress != false &&
                                route.destination.prefixLength == link.prefixLength &&
                                route.matches(ip) &&
                                (Build.VERSION.SDK_INT < 33 || route.type == android.net.RouteInfo.RTN_UNICAST)
                        }
                    ) {
                        candidates.put(JSONObject().put("name", iface).put("index", ifindex)
                            .put("ip", address).put("prefix", link.prefixLength)
                            .put("network_handle", network.networkHandle)
                            .put("network_generation", selected.generation))
                    }
                }
                if (!isOverlay && !notVpn) continue
                for (route in props.routes) prefix(route.destination.address, route.destination.prefixLength)
                interfaces.put(JSONObject()
                    .put("name", iface).put("index", ifindex ?: JSONObject.NULL)
                    .put("default", network == active).put("overlay", isOverlay)
                    .put("addresses", addresses))
            }
            return JSONObject().put("physical_prefixes", JSONArray(physical)).put("local_ips", JSONArray(local))
                .put("wifi_subnets", candidates)
                .put("interfaces", interfaces).put("vpn_identity", identity ?: JSONObject.NULL)
                .put("overlay_prefixes", JSONArray(overlay.map { (iface, ip, prefix) ->
                    JSONObject().put("iface", iface).put("ip", ip).put("prefix", prefix)
                }))
        }
    }
}
