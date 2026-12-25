# The gate of one project: the only way out of its closed network (net_rules/gate.rs starts it).
# Runs in Ducky's box image with what Debian's perl-base has. It answers DNS for the names that
# may be reached, with its own address, and passes HTTPS by the name in the TLS hello and HTTP
# by the Host of each request. Everything else gets nothing: no name, no pass.
use strict;
use warnings;
use Socket;
use IO::Socket::INET;
use IO::Select;

$| = 1;
$SIG{PIPE} = 'IGNORE';
$SIG{TERM} = $SIG{INT} = sub { exit 0 };

my $mode  = $ENV{DUCKY_MODE} || 'listed';
my @allow = split /,/, $ENV{DUCKY_ALLOW} || '';
my @block = split /,/, $ENV{DUCKY_BLOCK} || '';
my $self  = inet_aton($ENV{DUCKY_SELF} || '') or die "no address\n";
# Only the Rust tests set this: free ports on 127.0.0.1, and where a passed connection goes.
my %test  = map { split /=/, $_, 2 } split / /, $ENV{DUCKY_GATE_TEST} || '';
my $KIDS  = 200;
my $HEAD  = 65536;

# ── the rule: the same answers as Rules::may in net_rules.rs ──

sub is_host {
    my ($n) = @_;
    return length($n) <= 253 && $n =~ /\A(?:[a-z0-9_](?:[a-z0-9_-]{0,61}[a-z0-9_])?\.)+(?![0-9]+\z)[a-z0-9_](?:[a-z0-9_-]{0,61}[a-z0-9_])?\z/;
}

sub matches {
    my ($p, $h) = @_;
    return $p eq $h unless $p =~ s/\A\*//;
    return length($h) > length($p) && substr($h, -length($p)) eq $p;
}

# '' = may be reached, else why not.
sub refused {
    my ($h) = @_;
    return 'no name' unless is_host($h);
    for my $p (@block) { return "blocked by $p" if matches($p, $h) }
    return '' if $mode eq 'open';
    for my $p (@allow) { return '' if matches($p, $h) }
    return 'not on the list';
}

# One line per try, read back by the tab: `no 443 example.com not on the list`.
sub note {
    my ($word, $port, $h, $why) = @_;
    $h = '-' unless is_host($h);
    syswrite STDOUT, join(' ', $word, $port, $h, $why) . "\n";
}

# ── DNS ──

sub dns_answer {
    my ($q) = @_;
    return undef if length($q) < 17;
    my ($id, $flags, $count) = unpack 'nnn', $q;
    return undef if $flags & 0x8000 or $count != 1;
    my ($pos, @parts) = (12);
    while (1) {
        return undef if $pos >= length $q;
        my $n = ord substr $q, $pos++, 1;
        last unless $n;
        return undef if $n > 63 or $pos + $n > length $q;
        push @parts, substr $q, $pos, $n;
        $pos += $n;
    }
    return undef if $pos + 4 > length $q;
    my ($type) = unpack 'n', substr $q, $pos, 2;
    my $question = substr $q, 12, $pos + 4 - 12;
    my $h = lc join '.', @parts;
    my $reply = sub { my ($code, $n, $data) = @_; pack('n6', $id, 0x8080 | ($flags & 0x0100) | $code, 1, $n, 0, 0) . $question . $data };
    # A short name is one of the project's own that is not there: no try to get out.
    return $reply->(3, 0, '') unless is_host($h);
    if (my $why = refused($h)) {
        note('no', 53, $h, $why) if $type == 1;
        return $reply->(3, 0, '');
    }
    return $reply->(0, 0, '') unless $type == 1;
    return $reply->(0, 1, pack('n3Nna4', 0xc00c, 1, 1, 60, 4, $self));
}

sub dns_name_end {
    my ($m, $pos) = @_;
    while (1) {
        die "short\n" if $pos >= length $m;
        my $n = ord substr $m, $pos, 1;
        return $pos + 2 if $n >= 192;
        return $pos + 1 unless $n;
        $pos += $n + 1;
    }
}

# The IPv4 addresses in an answer to query $id.
sub dns_addresses {
    my ($m, $id) = @_;
    my @found;
    eval {
        my ($got, $flags, $qd, $an) = unpack 'n4', $m;
        die "other\n" if length($m) < 12 or $got != $id or !($flags & 0x8000) or $flags & 15;
        my $pos = 12;
        $pos = dns_name_end($m, $pos) + 4 for 1 .. $qd;
        for (1 .. $an) {
            $pos = dns_name_end($m, $pos);
            die "short\n" if $pos + 10 > length $m;
            my ($type, $class, $ttl, $len) = unpack 'nnNn', substr $m, $pos, 10;
            $pos += 10;
            die "short\n" if $pos + $len > length $m;
            push @found, substr $m, $pos, 4 if $type == 1 && $class == 1 && $len == 4;
            $pos += $len;
        }
        1;
    } or return;
    return @found;
}

my @servers;

sub resolve {
    my ($h) = @_;
    for my $server (@servers, @servers) {
        my ($ip, $port) = split /:/, $server;
        my $s = IO::Socket::INET->new(Proto => 'udp', PeerAddr => $ip, PeerPort => $port || 53) or next;
        my $id = int rand 65536;
        $s->send(pack('n6', $id, 0x0100, 1, 0, 0, 0) . join('', map { pack 'C/a', $_ } split /\./, $h) . pack('Cnn', 0, 1, 1));
        next unless IO::Select->new($s)->can_read(3);
        $s->recv(my $m, 4096);
        my @found = dns_addresses($m, $id);
        return @found if @found;
    }
    return;
}

# An address of the internet: not this PC, no home, company or container network, no group.
sub is_public {
    my ($a, $b, $c) = unpack 'C4', $_[0];
    return 0 if $a == 0 || $a == 10 || $a == 127 || $a >= 224;
    return 0 if $a == 100 && $b >= 64 && $b < 128;
    return 0 if $a == 169 && $b == 254;
    return 0 if $a == 172 && $b >= 16 && $b < 32;
    return 0 if $a == 192 && ($b == 168 || $b == 0 && $c == 0);
    return 0 if $a == 198 && ($b == 18 || $b == 19);
    return 1;
}

# ── passing ──

sub write_all {
    my ($to, $data) = @_;
    my $at = 0;
    while ($at < length $data) {
        my $n = syswrite $to, $data, length($data) - $at, $at;
        return 0 unless $n;
        $at += $n;
    }
    return 1;
}

# More bytes into $$buf before $until (0: no limit).
sub more {
    my ($from, $buf, $until) = @_;
    if ($until) {
        my $left = $until - time;
        return 0 if $left <= 0 or !IO::Select->new($from)->can_read($left);
    }
    return sysread $from, $$buf, 16384, length $$buf;
}

# Check the name, find its address and connect; the socket, or undef and why.
sub open_way {
    my ($h, $port) = @_;
    if (my $why = refused($h)) {
        note('no', $port, $h, $why);
        return (undef, $why);
    }
    my @found = resolve($h);
    if (!@found) {
        note('no', $port, $h, 'has no address');
        return (undef, 'has no address');
    }
    if (grep { !is_public($_) } @found) {
        note('no', $port, $h, 'leads to a private address');
        return (undef, 'leads to a private address');
    }
    splice @found, 4;
    for my $ip (map { inet_ntoa $_ } @found) {
        my ($to, $at) = split /:/, $test{"dial$port"} || "$ip:$port";
        my $s = IO::Socket::INET->new(Proto => 'tcp', PeerAddr => $to, PeerPort => $at, Timeout => 10) or next;
        setsockopt $s, SOL_SOCKET, SO_KEEPALIVE, 1;
        note('ok', $port, $h, 'passed');
        return ($s, '');
    }
    note('no', $port, $h, 'did not answer');
    return (undef, 'did not answer');
}

# $send copies the client's side in a process of its own, so neither side waits for the other.
sub join_both {
    my ($client, $server, $send) = @_;
    my $kid = fork;
    return unless defined $kid;
    if (!$kid) {
        $send->();
        exit 0;
    }
    my $buf = '';
    while (more($server, \$buf, 0)) {
        write_all($client, $buf) or last;
        $buf = '';
    }
    shutdown $client, 2;
    shutdown $server, 2;
    kill 'KILL', $kid;
    waitpid $kid, 0;
}

# ── HTTPS: the name in the TLS hello ──

# undef = not all of it is here yet, '' = no name to read.
sub tls_name {
    my ($buf) = @_;
    my ($hello, $pos) = ('', 0);
    while (1) {
        return undef if length($buf) < $pos + 5;
        my ($type, $major, $minor, $len) = unpack 'CCCn', substr $buf, $pos, 5;
        return '' if $type != 22 || $major != 3 || !$len || $len > 16640;
        return undef if length($buf) < $pos + 5 + $len;
        $hello .= substr $buf, $pos + 5, $len;
        $pos += 5 + $len;
        return '' if ord $hello != 1;
        next if length $hello < 4;
        my $need = 4 + unpack 'N', "\0" . substr $hello, 1, 3;
        return '' if $need > $HEAD;
        if (length $hello >= $need) { $hello = substr $hello, 4, $need - 4; last }
    }
    my $at = 0;
    my $take = sub { my ($n) = @_; die "short\n" if $at + $n > length $hello; $at += $n; substr $hello, $at - $n, $n };
    my $name = '';
    eval {
        $take->(34);
        $take->(unpack 'C', $take->(1));
        $take->(unpack 'n', $take->(2));
        $take->(unpack 'C', $take->(1));
        $take->(2);
        my $seen = 0;
        while ($at < length $hello) {
            my ($type, $len) = unpack 'nn', $take->(4);
            my $body = $take->($len);
            next if $type;
            die "two\n" if $seen++ or $len < 5;
            my ($all, $kind, $n) = unpack 'nCn', $body;
            die "odd\n" if $all != $len - 2 || $kind || $n != $len - 5;
            $name = lc substr $body, 5;
        }
        1;
    } or return '';
    return $name;
}

sub https {
    my ($client) = @_;
    my ($buf, $name, $until) = ('', undef, time + 15);
    until (defined($name = tls_name($buf))) {
        return if length $buf > $HEAD or !more($client, \$buf, $until);
    }
    my ($server) = open_way($name, 443);
    return unless $server;
    write_all($server, $buf) or return;
    join_both($client, $server, sub {
        my $data = '';
        while (more($client, \$data, 0)) {
            write_all($server, $data) or last;
            $data = '';
        }
        shutdown $server, 1;
    });
}

# ── HTTP: one request per connection, so the next one is checked again ──

# (host, head to send, length of the body or 'chunked'), or nothing for a request that two
# readers could read in two ways.
sub http_request {
    my ($head) = @_;
    return if $head =~ /\0|\r(?!\n)|(?<!\r)\n/;
    my ($first, @lines) = split /\r\n/, $head;
    return unless defined $first && $first =~ /\A([A-Z]+) (\S+) (HTTP\/1\.[01])\z/;
    my ($verb, $target, $version) = ($1, $2, $3);
    return if $verb eq 'CONNECT';
    my (@hosts, @lengths, @codings, @keep);
    for (@lines) {
        return unless /\A([!#\$%&'*+.^_`|~0-9A-Za-z-]+):[ \t]*(.*?)[ \t]*\z/;
        my ($key, $value) = (lc $1, $2);
        next if $key =~ /\A(?:connection|proxy-connection|keep-alive|upgrade|http2-settings)\z/;
        push @hosts,   lc $value if $key eq 'host';
        push @lengths, $value    if $key eq 'content-length';
        push @codings, lc $value if $key eq 'transfer-encoding';
        push @keep, $_;
    }
    return if @hosts != 1 || @lengths > 1 || @codings > 1 || @lengths && @codings;
    return if @codings && $codings[0] ne 'chunked' or @lengths && $lengths[0] !~ /\A[0-9]{1,15}\z/;
    if ($target =~ s/\Ahttp:\/\/([^\/?#]*)//i) {
        return if lc $1 ne $hosts[0];
        $target = "/$target" unless $target =~ /\A\//;
    }
    return unless $target =~ /\A(?:\/|\*\z)/;
    (my $host = $hosts[0]) =~ s/:[0-9]*\z//;
    return ($host, join("\r\n", "$verb $target $version", @keep, 'Connection: close', '', ''), @codings ? 'chunked' : $lengths[0] || 0);
}

# Exactly the body and nothing after it: what follows would be a request nobody checked.
sub send_body {
    my ($client, $server, $buf, $body) = @_;
    my $bytes = sub {
        my ($n) = @_;
        while ($n) {
            return 0 unless length $buf or more($client, \$buf, 0);
            my $part = substr $buf, 0, $n, '';
            write_all($server, $part) or return 0;
            $n -= length $part;
        }
        return 1;
    };
    return $bytes->($body) if $body ne 'chunked';
    my $line = sub {
        until ($buf =~ /\n/) { return undef if length $buf > 8192 or !more($client, \$buf, 0) }
        return $buf =~ s/\A([^\r\n]*)\r\n// ? $1 : undef;
    };
    while (1) {
        my $size = $line->();
        return unless defined $size && $size =~ /\A([0-9A-Fa-f]{1,8})[ \t]*(?:;.*)?\z/;
        my $n = hex $1;
        write_all($server, sprintf "%x\r\n", $n) or return;
        last unless $n;
        $bytes->($n) or return;
        my $end = $line->();
        return unless defined $end && $end eq '';
        write_all($server, "\r\n") or return;
    }
    # Trailers are dropped.
    while (1) {
        my $trailer = $line->();
        return unless defined $trailer;
        last if $trailer eq '';
    }
    write_all($server, "\r\n");
}

sub http {
    my ($client) = @_;
    my ($buf, $until) = ('', time + 15);
    until ($buf =~ /\r?\n\r?\n/) {
        return if length $buf > $HEAD or !more($client, \$buf, $until);
    }
    my $say = sub { my ($code, $text) = @_; write_all($client, "HTTP/1.1 $code\r\nContent-Type: text/plain\r\nContent-Length: " . length($text) . "\r\nConnection: close\r\n\r\n$text") };
    my $end = index $buf, "\r\n\r\n";
    my ($host, $head, $body) = $end < 0 ? () : http_request(substr $buf, 0, $end);
    if (!defined $host) {
        note('no', 80, '-', 'no name');
        return $say->('400 Bad Request', "Ducky: this request has no single name to check.\n");
    }
    my ($server, $why) = open_way($host, 80);
    return $say->('403 Forbidden', 'Ducky: ' . (is_host($host) ? $host : 'this address') . " was not reached: $why.\n") unless $server;
    write_all($server, $head) or return;
    my $rest = substr $buf, $end + 4;
    join_both($client, $server, sub {
        send_body($client, $server, $rest, $body);
        # The answer is still on its way: the other side ends this process.
        sleep 3600;
    });
}

# ── the loop ──

if ($test{upstream}) {
    @servers = ($test{upstream});
} elsif (open my $f, '<', '/etc/resolv.conf') {
    # Read before the gate joins the closed network, whose name server asks this gate.
    /\Anameserver\s+([0-9.]+)\s*\z/ and push @servers, $1 while <$f>;
}
die "no name server\n" unless @servers;

my $bind = $test{upstream} ? '127.0.0.1' : '0.0.0.0';
my $at = sub { $test{upstream} ? 0 : $_[0] };
my $udp = IO::Socket::INET->new(Proto => 'udp', LocalAddr => $bind, LocalPort => $at->(53)) or die "port 53: $!\n";
my %tcp;
for my $port (53, 80, 443) {
    my $s = IO::Socket::INET->new(Proto => 'tcp', LocalAddr => $bind, LocalPort => $at->($port), Listen => 128, ReuseAddr => 1) or die "port $port: $!\n";
    $tcp{fileno $s} = [$s, $port];
}
my $all = IO::Select->new($udp, map { $_->[0] } values %tcp);
my %port_of = map { $_->[1] => $_->[0]->sockport } values %tcp;
print join(' ', 'ready', $udp->sockport, @port_of{53, 80, 443}), "\n";

my %kids;
while (1) {
    my @ready = $all->can_read(5);
    while ((my $gone = waitpid -1, 1) > 0) { delete $kids{$gone} }
    for my $s (@ready) {
        if ($s == $udp) {
            my $from = $udp->recv(my $q, 1500);
            my $reply = defined $from ? dns_answer($q) : undef;
            $udp->send($reply, 0, $from) if defined $reply;
            next;
        }
        my $port = $tcp{fileno $s}[1];
        my $client = $s->accept or next;
        # Full: this one is closed, and tries again.
        next if keys %kids >= $KIDS;
        my $kid = fork;
        next unless defined $kid;
        if ($kid) { $kids{$kid} = 1; next }
        close $_->[0] for values %tcp;
        close $udp;
        srand;
        setsockopt $client, SOL_SOCKET, SO_KEEPALIVE, 1;
        if ($port == 443) { https($client) }
        elsif ($port == 80) { http($client) }
        else {
            my ($buf, $until) = ('', time + 5);
            1 while length $buf < 2 and more($client, \$buf, $until);
            if (length $buf >= 2) {
                my $n = unpack 'n', $buf;
                1 while length $buf < 2 + $n and more($client, \$buf, $until);
                my $reply = dns_answer(substr $buf, 2);
                write_all($client, pack 'n/a', $reply) if defined $reply;
            }
        }
        exit 0;
    }
}
