package main

import (
	"bytes"
	"fmt"
	"io"
	"net"
	"net/http"
	"os"
	"os/exec"
	"runtime"
	"sync"
)

func runWorkload(tag string, workers, rounds int) {
	var (
		wg      sync.WaitGroup
		mu      sync.Mutex
		shared  int64
		pool    = sync.Pool{New: func() any { return make([]byte, 32*1024) }}
		payload = bytes.Repeat([]byte("rewind-go-gc-"), 256)
	)

	ln, err := net.Listen("tcp", "127.0.0.1:0")
	if err != nil {
		panic(err)
	}
	srv := &http.Server{
		Handler: http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
			buf := pool.Get().([]byte)
			defer pool.Put(buf)
			_, _ = io.Copy(io.Discard, r.Body)
			w.WriteHeader(http.StatusOK)
			_, _ = w.Write(payload[:512])
		}),
	}
	go func() {
		_ = srv.Serve(ln)
	}()
	defer srv.Close()

	client := &http.Client{
		Transport: &http.Transport{
			MaxIdleConnsPerHost: workers,
		},
	}
	defer client.CloseIdleConnections()
	url := "http://" + ln.Addr().String() + "/ping"

	ch := make(chan []byte, workers*2)
	for w := range workers {
		wg.Add(1)
		go func(id int) {
			defer wg.Done()
			var keep [][]byte
			for r := range rounds {
				buf := make([]byte, 64*1024)
				buf[0] = byte(id ^ r)
				buf[len(buf)-1] = byte(r)
				if r%3 == 0 {
					keep = append(keep, buf)
					if len(keep) > 8 {
						keep = keep[len(keep)-4:]
					}
				}
				mu.Lock()
				shared += int64(buf[0]) + 1
				mu.Unlock()
				if r%15 == 0 {
					runtime.GC()
				}
				if r%12 == 0 {
					resp, err := client.Post(url, "application/octet-stream", bytes.NewReader(payload))
					if err != nil {
						panic(err)
					}
					_, _ = io.Copy(io.Discard, resp.Body)
					resp.Body.Close()
				}
				select {
				case ch <- buf[:128]:
				default:
				}
			}
		}(w)
	}

	done := make(chan struct{})
	go func() {
		wg.Wait()
		close(done)
	}()

	drained := 0
	for {
		select {
		case <-ch:
			drained++
		case <-done:
			var ms runtime.MemStats
			runtime.ReadMemStats(&ms)
			fmt.Printf("GO_GC_OK tag=%s procs=%d numgc=%d shared=%d drained=%d\n",
				tag, runtime.GOMAXPROCS(0), ms.NumGC, shared, drained)
			return
		}
	}
}

func main() {
	if len(os.Args) > 1 && os.Args[1] == "--child" {
		runWorkload("child", 4, 24)
		return
	}
	fmt.Printf("GO_GC_START procs=%d version=%s\n", runtime.GOMAXPROCS(0), runtime.Version())
	runWorkload("parent", 8, 48)

	// Exercise fork+exec deduplication and exit uprobe refcount cleanup.
	cmd := exec.Command(os.Args[0], "--child")
	cmd.Stdout = os.Stdout
	cmd.Stderr = os.Stderr
	if err := cmd.Run(); err != nil {
		panic(err)
	}
	fmt.Println("GO_GC_ALL_DONE")
}
