FROM golang:1.24-alpine AS build
WORKDIR /src
COPY go.mod server.go ./
RUN CGO_ENABLED=0 go build -o /server .

FROM alpine:3
COPY --from=build /server /server
CMD ["/server"]
