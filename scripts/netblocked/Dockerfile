FROM debian:bookworm-slim
ENV DEBIAN_FRONTEND=noninteractive
RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates curl gnupg unzip strace python3 procps lsb-release && rm -rf /var/lib/apt/lists/*
# gh
RUN curl -fsSL https://cli.github.com/packages/githubcli-archive-keyring.gpg -o /usr/share/keyrings/gh.gpg \
 && echo "deb [signed-by=/usr/share/keyrings/gh.gpg] https://cli.github.com/packages stable main" > /etc/apt/sources.list.d/gh.list
# gcloud
RUN curl -fsSL https://packages.cloud.google.com/apt/doc/apt-key.gpg | gpg --dearmor -o /usr/share/keyrings/gcloud.gpg \
 && echo "deb [signed-by=/usr/share/keyrings/gcloud.gpg] https://packages.cloud.google.com/apt cloud-sdk main" > /etc/apt/sources.list.d/gcloud.list
# az
RUN curl -fsSL https://packages.microsoft.com/keys/microsoft.asc | gpg --dearmor -o /usr/share/keyrings/ms.gpg \
 && echo "deb [signed-by=/usr/share/keyrings/ms.gpg] https://packages.microsoft.com/repos/azure-cli/ bookworm main" > /etc/apt/sources.list.d/az.list
RUN apt-get update && apt-get install -y --no-install-recommends gh google-cloud-cli azure-cli && rm -rf /var/lib/apt/lists/*
# aws v2 and kubectl
RUN arch=$(uname -m) && curl -fsSL "https://awscli.amazonaws.com/awscli-exe-linux-$arch.zip" -o /tmp/a.zip && unzip -q /tmp/a.zip -d /tmp && /tmp/aws/install && rm -rf /tmp/a.zip /tmp/aws
RUN k=$(case $(uname -m) in aarch64) echo arm64;; *) echo amd64;; esac) && v=$(curl -fsSL https://dl.k8s.io/release/stable.txt) && curl -fsSL "https://dl.k8s.io/release/$v/bin/linux/$k/kubectl" -o /usr/local/bin/kubectl && chmod +x /usr/local/bin/kubectl
