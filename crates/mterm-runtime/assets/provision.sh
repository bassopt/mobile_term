#!/bin/sh
# Runs inside a fresh Alpine to make the image that ships with the app.
set -e
export HOME=/root LANG=C.UTF-8

attempt=1
until apk update; do
    [ "$attempt" -lt 6 ] || exit 1
    attempt=$((attempt + 1))
    sleep 30
done
apk add --no-cache \
    bash bash-completion ca-certificates coreutils curl diffutils fastfetch git grep \
    htop less mc nano ncurses openssh-client-default shadow tar vim wget \
    zsh zsh-autosuggestions zsh-completions zsh-syntax-highlighting

# bash instead of BusyBox ash, as before.
sed -i 's#^\(root:.*\):/bin/a\{0,1\}sh$#\1:/bin/bash#' /etc/passwd

# Where rc files written for Debian and its derivatives look for the plugins.
for plugin in zsh-autosuggestions zsh-syntax-highlighting; do
    ln -s "zsh/plugins/$plugin" "/usr/share/$plugin"
done

# System-wide, so that a user's own ~/.zshrc adds to it instead of losing it.
mkdir -p /etc/zsh
cat >>/etc/zsh/zshrc <<'ZSH'

# MobileTerm: completion, suggestions and history.
autoload -Uz compinit && compinit -C
zstyle ':completion:*' menu select
zstyle ':completion:*' matcher-list 'm:{a-z}={A-Z}'
HISTFILE=${HISTFILE:-$HOME/.zsh_history} HISTSIZE=2000 SAVEHIST=2000
setopt share_history hist_ignore_dups
bindkey -e
source /usr/share/zsh/plugins/zsh-autosuggestions/zsh-autosuggestions.zsh
ZSH

# Index the completions once here rather than on the first launch.
zsh -f -c 'autoload -Uz compinit && compinit -d /root/.zcompdump && zcompile /root/.zcompdump'

rm -rf /var/cache/apk/* /var/log/*.log
