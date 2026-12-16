# RIX

目标：使用rust实现一个兼容nginx配置文件的nginx平替产品

需求：

1. 能够解析和使用nginx site的配置
  
2. 兼容Nginx功能：
  
  1. web服务器功能，包括：静态资源托管、虚拟主机、http、http/2、http/3、GZip压缩。需要能够修改header和cookie
    
  2. 反向代理与负载均衡。需要能够路径重写(path rewrite)、修改header和cookie、session粘滞
    
  3. 安全与流量管控：限流、访问控制、防盗链
    
  4. 协议支持：支持websocket、TCP/UDP代理
    
  5. 日志管理：需要实现快速日志轮转，且在大量日志时不影响性能
    

架构需求：

功能按照模块化设计，并提供第三方模块扩展接口。

第三方模块应该采用动态库的形式部署

性能需求：最少应该和nginx的性能持平