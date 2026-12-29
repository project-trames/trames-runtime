// SPDX-License-Identifier: GPL-3.0-or-later
// Test-only HTTP/3 echo endpoint. Bind only to the host loopback device.
// The guest receives the public, per-run test certificate as a trust anchor.
package main

import (
	"bytes"
	"crypto/ed25519"
	"crypto/rand"
	"crypto/tls"
	"crypto/x509"
	"encoding/base64"
	"fmt"
	"io"
	"log"
	"math/big"
	"net"
	"net/http"
	"os"
	"sync"
	"time"

	"github.com/quic-go/quic-go/http3"
)

const size = 64 << 10
const streams = 4

func check(err error) {
	if err != nil {
		log.Fatal(err)
	}
}

func serve(family string) {
	addr, alias := "127.0.0.1", "192.0.2.2"
	if family == "6" {
		addr, alias = "::1", "2001:db8::2"
	}
	conn, err := net.ListenPacket("udp"+family, net.JoinHostPort(addr, "0"))
	check(err)
	defer conn.Close()
	pub, key, err := ed25519.GenerateKey(rand.Reader)
	check(err)
	now := time.Now()
	tmpl := &x509.Certificate{
		SerialNumber: big.NewInt(1), NotBefore: now.Add(-time.Hour), NotAfter: now.Add(time.Hour),
		IPAddresses: []net.IP{net.ParseIP(alias), net.ParseIP(addr)},
		KeyUsage:    x509.KeyUsageDigitalSignature, ExtKeyUsage: []x509.ExtKeyUsage{x509.ExtKeyUsageServerAuth},
	}
	cert, err := x509.CreateCertificate(rand.Reader, tmpl, tmpl, pub, key)
	check(err)
	srv := http3.Server{
		TLSConfig: &tls.Config{Certificates: []tls.Certificate{{Certificate: [][]byte{cert}, PrivateKey: key}}},
		Handler: http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
			if r.Method != "POST" || r.ProtoMajor != 3 || r.URL.Path != "/echo" {
				http.Error(w, "unexpected request", 400)
				return
			}
			b, e := io.ReadAll(io.LimitReader(r.Body, size+1))
			if e != nil || len(b) != size {
				http.Error(w, "unexpected size", 400)
				return
			}
			w.Header().Set("Content-Type", "application/octet-stream")
			_, _ = w.Write(b)
		}),
	}
	fmt.Println(conn.LocalAddr().(*net.UDPAddr).Port, base64.StdEncoding.EncodeToString(cert))
	check(srv.Serve(conn))
}

func run(endpoint, anchor string) {
	cert, err := base64.StdEncoding.DecodeString(anchor)
	check(err)
	leaf, err := x509.ParseCertificate(cert)
	check(err)
	roots := x509.NewCertPool()
	roots.AddCert(leaf)
	tr := &http3.Transport{TLSClientConfig: &tls.Config{RootCAs: roots}}
	defer tr.Close()
	client := http.Client{Transport: tr, Timeout: 25 * time.Second}
	start := time.Now()
	var wg sync.WaitGroup
	for i := 0; i < streams; i++ {
		wg.Add(1)
		go func(i int) {
			defer wg.Done()
			data := make([]byte, size)
			for j := range data {
				data[j] = byte(j*7 + j/1009 + i)
			}
			r, err := client.Post("https://"+endpoint+"/echo", "application/octet-stream", bytes.NewReader(data))
			check(err)
			defer r.Body.Close()
			b, err := io.ReadAll(io.LimitReader(r.Body, size+1))
			check(err)
			if r.StatusCode != 200 || r.ProtoMajor != 3 || r.TLS == nil || r.TLS.NegotiatedProtocol != "h3" || !bytes.Equal(data, b) {
				log.Fatal("HTTP/3 echo mismatch")
			}
		}(i)
	}
	wg.Wait()
	fmt.Printf("HTTP/3 h3 streams=%d bytes_each_way=%d elapsed_ms=%d\n", streams, streams*size, time.Since(start).Milliseconds())
}

func main() {
	if len(os.Args) == 3 && os.Args[1] == "server" && (os.Args[2] == "4" || os.Args[2] == "6") {
		serve(os.Args[2])
		return
	}
	if len(os.Args) == 4 && os.Args[1] == "client" {
		run(os.Args[2], os.Args[3])
		return
	}
	log.Fatal("use server 4|6 or client address:port base64-certificate")
}
