//go:build android

package main

/*
#include <jni.h>
static inline jsize length(JNIEnv *env, jbyteArray input) {
	return input == NULL ? 0 : (*env)->GetArrayLength(env, input);
}
static inline void readBytes(JNIEnv *env, jbyteArray input, jsize size, jbyte *data) {
	(*env)->GetByteArrayRegion(env, input, 0, size, data);
}
static inline jbyteArray outputBytes(JNIEnv *env, jsize length, const jbyte *data) {
	jbyteArray result = (*env)->NewByteArray(env, length);
	if (result != NULL) (*env)->SetByteArrayRegion(env, result, 0, length, data);
	return result;
}
*/
import "C"

import (
	"encoding/json"
	"errors"
	"net"
	"net/netip"
	"net/url"
	"sync"
	"unsafe"

	"github.com/fluffydisk/airdrop-linux/tsnet-helper/mobile"
	"tailscale.com/net/netmon"
)

var (
	nodeMu      sync.Mutex
	node        *mobile.Node
	interfaceMu sync.RWMutex
	interfaces  []netmon.Interface
)

type command struct {
	Operation string   `json:"operation"`
	Root      string   `json:"root"`
	Link      string   `json:"link"`
	Name      string   `json:"name"`
	Path      string   `json:"path"`
	Interface string   `json:"interface"`
	Addresses []string `json:"addresses"`
}

type reply struct {
	Result any    `json:"result,omitempty"`
	Error  string `json:"error,omitempty"`
}

func main() {}

func init() {
	netmon.RegisterInterfaceGetter(func() ([]netmon.Interface, error) {
		interfaceMu.RLock()
		defer interfaceMu.RUnlock()
		return append([]netmon.Interface(nil), interfaces...), nil
	})
}

//export Java_io_github_fluffydisk_airdrop_android_NativeBridge_call
func Java_io_github_fluffydisk_airdrop_android_NativeBridge_call(env *C.JNIEnv, _ C.jclass, input C.jbyteArray) C.jbyteArray {
	length := int(C.length(env, input))
	var result reply
	if length > 0 && length <= 16384 {
		bytes := make([]byte, length)
		C.readBytes(env, input, C.jsize(length), (*C.jbyte)(unsafe.Pointer(&bytes[0])))
		var request command
		if err := json.Unmarshal(bytes, &request); err == nil {
			data, err := dispatch(request)
			if err == nil {
				result.Result = data
			} else {
				var networkError *url.Error
				if errors.As(err, &networkError) {
					result.Error = "The workspace is unreachable. Check its link and make sure both devices are on the same tailnet."
				} else {
					result.Error = err.Error()
				}
			}
		} else {
			result.Error = "Invalid app request"
		}
	} else {
		result.Error = "Invalid app request size"
	}
	data, _ := json.Marshal(result)
	return C.outputBytes(env, C.jsize(len(data)), (*C.jbyte)(unsafe.Pointer(&data[0])))
}

func dispatch(request command) (any, error) {
	switch request.Operation {
	case "start":
		nodeMu.Lock()
		defer nodeMu.Unlock()
		if node != nil {
			if node.Status().State != "Error" {
				return node.Status(), nil
			}
			node.Close()
			node = nil
		}
		service, err := mobile.Start(request.Root)
		if err != nil {
			return nil, err
		}
		node = service
		return node.Status(), nil
	case "stop":
		nodeMu.Lock()
		defer nodeMu.Unlock()
		if node != nil {
			node.Close()
			node = nil
		}
		return nil, nil
	case "network":
		updateNetwork(request.Interface, request.Addresses)
		return nil, nil
	}

	nodeMu.Lock()
	active := node
	nodeMu.Unlock()
	if active == nil {
		if request.Operation == "status" {
			return mobile.Status{State: "Stopped"}, nil
		}
		return nil, errors.New("Start Tailscale first")
	}
	switch request.Operation {
	case "status":
		return active.Status(), nil
	case "list":
		return active.List(request.Link)
	case "upload":
		return nil, active.Upload(request.Link, request.Name, request.Path)
	case "download":
		return active.Download(request.Link, request.Name)
	case "local":
		return mobile.LocalFiles(active.Inbox())
	case "receive":
		return active.Receive()
	case "stop-receiving":
		return nil, active.StopReceiving()
	default:
		return nil, errors.New("Unknown app request")
	}
}

func updateNetwork(name string, addresses []string) {
	var next []netmon.Interface
	if name != "" {
		addrs := make([]net.Addr, 0, len(addresses))
		for _, address := range addresses {
			prefix, err := netip.ParsePrefix(address)
			if err != nil {
				continue
			}
			addrs = append(addrs, &net.IPNet{IP: prefix.Addr().AsSlice(),
				Mask: net.CIDRMask(prefix.Bits(), prefix.Addr().BitLen())})
		}
		// Android restricts the netlink interface list. Use the interface and
		// address information from ConnectivityManager instead.
		next = []netmon.Interface{{
			Interface: &net.Interface{Index: 1, Name: name, MTU: 1500, Flags: net.FlagUp | net.FlagRunning},
			AltAddrs:  addrs,
		}}
	}
	interfaceMu.Lock()
	interfaces = next
	interfaceMu.Unlock()
	netmon.UpdateLastKnownDefaultRouteInterface(name)
	nodeMu.Lock()
	defer nodeMu.Unlock()
	if node != nil {
		node.NetworkChanged()
	}
}
