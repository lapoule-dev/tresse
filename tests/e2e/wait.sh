# Sourced by the end-to-end scripts: wait for a server rather than sleep
# and hope. A fixed pause is too short on a loaded runner, and a client
# that arrives before its server listens is refused, which the proxy
# rightly turns into a reset: the test then fails for the script's own
# race.
#
#   listening <netns> <tcp|udp> <port> [seconds]
#
# Returns once something in <netns> listens on <port>, or fails after
# <seconds> (10 by default).
listening() {
  local ns="$1" proto="$2" port="$3" tries=$(( ${4:-10} * 20 )) flag=t
  [ "$proto" = udp ] && flag=u
  for _ in $(seq 1 "$tries"); do
    [ -n "$(ip netns exec "$ns" ss -Hln$flag "sport = :$port" 2> /dev/null)" ] && return 0
    sleep 0.05
  done
  echo "nothing listens on $proto port $port in $ns" >&2
  return 1
}

#   iperf_ready <server log> <n> [seconds]
#
# Returns once the iperf3 server has announced its <n>th test. The server
# keeps its TCP port open while a test runs and answers "busy" to anyone
# who connects before it has finished with the previous client; that end
# travels through the tunnel on one stream and the next client's opening
# on another, on paths of different delays, so the second can arrive
# first. Only the server's own log says when it is free again.
iperf_ready() {
  local log="$1" n="$2" tries=$(( ${3:-10} * 20 ))
  for _ in $(seq 1 "$tries"); do
    [ "$(grep -c 'Server listening' "$log" 2> /dev/null)" -ge "$n" ] && return 0
    sleep 0.05
  done
  echo "the iperf3 server did not announce test $n" >&2
  return 1
}
