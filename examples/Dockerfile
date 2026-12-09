FROM haiku:latest

# Build a tiny Haiku application image.
WORKDIR /boot/home

COPY hello.sh /boot/home/hello.sh
RUN chmod +x /boot/home/hello.sh && \
    echo "built at $(date -u)" > /boot/home/build-stamp

ENV APP_HOME=/boot/home
LABEL org.example.app="hello"

CMD ["/boot/system/bin/bash", "/boot/home/hello.sh"]
