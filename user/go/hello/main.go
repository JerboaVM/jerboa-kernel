// A Go program: the runtime is the test. It starts threads with clone,
// parks them on futexes, preempts goroutines with signals on an alternate
// stack, polls with epoll and collects garbage across all of it.
//
// Every check prints a line; the last line is "go: ok".
package main

import (
	"fmt"
	"net"
	"os"
	"runtime"
	"sort"
	"sync"
	"sync/atomic"
	"time"
)

func check(what string, ok bool) {
	if !ok {
		fmt.Println("FAIL:", what)
		os.Exit(1)
	}
	fmt.Println("ok:", what)
}

// What route netlink tells Go about the machine: the loopback and one
// card, with the address the host gave it.
func interfaces() {
	ifs, err := net.Interfaces()
	check("the interfaces can be listed", err == nil && len(ifs) == 2)
	lo, eth := ifs[0], ifs[1]
	check("the first is the loopback, up", lo.Name == "lo" && lo.Flags&net.FlagLoopback != 0 && lo.Flags&net.FlagUp != 0)
	check("the second is the card, with its hardware address", eth.Name == "eth0" && len(eth.HardwareAddr) == 6 && eth.MTU >= 576 && eth.Flags&net.FlagUp != 0)
	addrs, err := eth.Addrs()
	check("the card has the address the host gave", err == nil && len(addrs) == 1 && addrs[0].String() == "10.0.2.15/24")
	all, err := net.InterfaceAddrs()
	check("every address of the machine", err == nil && len(all) == 2)
	byName, err := net.InterfaceByName("eth0")
	check("an interface by its name", err == nil && byName.Index == 2)
	fmt.Println("go: ok")
	os.Exit(7)
}

func main() {
	if len(os.Args) > 1 && os.Args[1] == "interfaces" {
		interfaces()
	}
	fmt.Printf("go: %s on %s/%s, %d CPUs\n", runtime.Version(), runtime.GOOS, runtime.GOARCH, runtime.NumCPU())
	check("the runtime sees its CPUs", runtime.NumCPU() >= 1)
	check("arguments and environment arrive", len(os.Args) >= 1 && os.Getenv("GREETING") == "hola")

	// Goroutines and channels.
	const workers, items = 32, 20000
	in := make(chan int, 64)
	out := make(chan int, 64)
	var wg sync.WaitGroup
	for w := 0; w < workers; w++ {
		wg.Add(1)
		go func() {
			defer wg.Done()
			for v := range in {
				out <- v * 2
			}
		}()
	}
	go func() {
		for i := 0; i < items; i++ {
			in <- i
		}
		close(in)
	}()
	go func() { wg.Wait(); close(out) }()
	sum := 0
	for v := range out {
		sum += v
	}
	check("channels deliver every item once", sum == items*(items-1))

	// A mutex under contention.
	var mu sync.Mutex
	counter := 0
	for w := 0; w < 16; w++ {
		wg.Add(1)
		go func() {
			defer wg.Done()
			for i := 0; i < 20000; i++ {
				mu.Lock()
				counter++
				mu.Unlock()
			}
		}()
	}
	wg.Wait()
	check("a mutex under contention loses no update", counter == 16*20000)

	// Goroutines that never yield: only a signal can preempt them.
	var spins atomic.Int64
	stop := make(chan struct{})
	for w := 0; w < 2*runtime.NumCPU(); w++ {
		go func() {
			for {
				select {
				case <-stop:
					return
				default:
				}
				for i := 0; i < 1_000_000; i++ {
					spins.Add(1)
				}
			}
		}()
	}
	started := time.Now()
	ticks := 0
	ticker := time.NewTicker(2 * time.Millisecond)
	for ticks < 20 {
		<-ticker.C
		ticks++
	}
	ticker.Stop()
	close(stop)
	took := time.Since(started)
	check(fmt.Sprintf("timers fire while every CPU is busy (%v)", took), took >= 40*time.Millisecond && took < 5*time.Second && spins.Load() > 0)

	// Garbage collection with all of that going on.
	var before runtime.MemStats
	runtime.ReadMemStats(&before)
	keep := make([][]byte, 0, 64)
	total := 0
	for i := 0; i < 4000; i++ {
		b := make([]byte, 64*1024)
		b[i%len(b)] = byte(i)
		total += len(b)
		if i%64 == 0 {
			keep = append(keep, b)
		}
	}
	runtime.GC()
	var after runtime.MemStats
	runtime.ReadMemStats(&after)
	check("the collector ran and gave memory back", after.NumGC > before.NumGC && after.HeapAlloc < uint64(total)/4 && len(keep) > 0)

	// Sleep and the clocks.
	started = time.Now()
	time.Sleep(25 * time.Millisecond)
	took = time.Since(started)
	check(fmt.Sprintf("sleep lasts as long as asked (%v)", took), took >= 25*time.Millisecond && took < time.Second)

	// Pipes through the network poller.
	r, w, err := os.Pipe()
	check("a pipe can be made", err == nil)
	go func() {
		time.Sleep(10 * time.Millisecond)
		w.Write([]byte("through the poller"))
		w.Close()
	}()
	buf := make([]byte, 64)
	n, err := r.Read(buf)
	check("a goroutine blocked on a pipe is woken", err == nil && string(buf[:n]) == "through the poller")
	_, err = r.Read(buf)
	check("and sees the end of the pipe", err != nil)
	r.SetReadDeadline(time.Now().Add(10 * time.Millisecond))

	// Maps, sorting, formatting: ordinary work.
	m := map[string]int{}
	for i := 0; i < 5000; i++ {
		m[fmt.Sprintf("key-%d", i)] = i
	}
	keys := make([]string, 0, len(m))
	for k := range m {
		keys = append(keys, k)
	}
	sort.Strings(keys)
	check("maps and sorting work", len(keys) == 5000 && keys[0] == "key-0" && m["key-4999"] == 4999)

	// A panic that is recovered unwinds the stack properly.
	recovered := func() (r any) {
		defer func() { r = recover() }()
		var p *int
		return *p
	}()
	check("a nil dereference becomes a recoverable panic", recovered != nil)

	fmt.Println("go: ok")
	os.Exit(7)
}
