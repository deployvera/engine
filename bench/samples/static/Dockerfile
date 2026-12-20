FROM busybox
COPY index.html style.css app.js /www/
CMD ["sh", "-c", "exec httpd -f -p $PORT -h /www"]
